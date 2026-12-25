//! `wt step copy-ignored` — copy gitignored files matching
//! `step.copy-ignored.include` or `.worktreeinclude`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use color_print::cformat;
use worktrunk::copy::{
    CopyMode, check_reflink_support_readonly, copy_dir_recursive_with_mode, copy_leaf_with_mode,
    ensure_path_within_root, preview_copy, supports_reflink,
};
use worktrunk::git::{Repository, path_dir_name};
use worktrunk::path::format_path_for_display;
use worktrunk::progress::{Progress, format_bytes, format_reflink_paren};
use worktrunk::styling::{
    eprintln, format_with_gutter, hint_message, info_message, println, success_message, verbosity,
};

use crate::output::print_json;

use super::shared::{
    list_and_filter_ignored_entries, load_include_lines, resolve_copy_ignored_config,
};

/// Add the five counts a result payload reports, all zero, to an exit that
/// copied nothing.
///
/// An `outcome: "planned"` payload takes none of them. It reports what *would*
/// be copied, so a file count and a reflink split have nothing to describe, and
/// leaving them out keeps `planned` one shape whether or not anything matched:
/// the two `!dry_run`-gated early returns reach it with an empty entry list,
/// the main path with a full one.
///
/// `same_worktree` is not a plan. It is a no-op exit in either mode, carrying
/// no `dry_run` key, so it takes the zeroed counts unconditionally.
fn insert_empty_counts(payload: &mut serde_json::Value) {
    let obj = payload
        .as_object_mut()
        .expect("the json! macro above produced an object");
    for key in ["files", "bytes", "reflinked", "written", "existing"] {
        obj.insert(key.to_string(), serde_json::json!(0));
    }
}

/// Handle `wt step copy-ignored` command
///
/// Copies gitignored files from a source worktree to a destination worktree.
/// When `step.copy-ignored.include` is set, or else a `.worktreeinclude` file
/// exists, only files matching both those include patterns and gitignore
/// patterns are copied. With neither, all gitignored files are copied. Uses COW
/// (reflink) when available for efficient copying of large directories like
/// `target/`.
pub fn step_copy_ignored(
    from: Option<&str>,
    to: Option<&str>,
    dry_run: bool,
    force: bool,
    require_include: bool,
    format: crate::cli::SwitchFormat,
) -> anyhow::Result<()> {
    // Self-lower only when we're running inside a background hook pipeline
    // (parent `wt` sets `WORKTRUNK_FOREGROUND=-1` on the detached runner).
    // Foreground callers — interactive `wt step copy-ignored` and synchronous
    // `pre-*` hook pipelines — are the UI the user is waiting on and must not
    // be I/O-throttled by `taskpolicy -b` on macOS.
    if worktrunk::priority::in_background_hook() {
        worktrunk::priority::lower_current_process();
    }
    let json_mode = format == crate::cli::SwitchFormat::Json;
    let repo = Repository::current()?;
    let copy_ignored_config = resolve_copy_ignored_config(&repo)?;
    let reflink_only = copy_ignored_config.reflink_only();

    // Resolve source and destination worktree paths
    let (source_path, source_context) = match from {
        Some(selector) => {
            let (path, branch) = repo.require_worktree(selector)?;
            let context = branch.unwrap_or_else(|| path_dir_name(&path).to_string());
            (path, context)
        }
        None => {
            // Default source is the primary worktree (main worktree for normal repos,
            // default branch worktree for bare repos).
            let path = repo.primary_worktree()?.ok_or_else(|| {
                anyhow::anyhow!(
                    "No primary worktree found (bare repo with no default branch worktree)"
                )
            })?;
            let context = path_dir_name(&path).to_string();
            (path, context)
        }
    };

    let dest_path = repo.require_worktree(to.unwrap_or("@"))?.0;

    if source_path == dest_path {
        if json_mode {
            let mut payload = serde_json::json!({
                "outcome": "same_worktree",
                "from": source_path,
                "to": dest_path,
                "entries": Vec::<serde_json::Value>::new(),
            });
            insert_empty_counts(&mut payload);
            return print_json(&payload);
        } else {
            eprintln!(
                "{}",
                info_message("Source and destination are the same worktree")
            );
        }
        return Ok(());
    }

    let worktree_paths: Vec<PathBuf> = repo
        .list_worktrees()?
        .iter()
        .map(|wt| wt.path.clone())
        .collect();

    let include_lines = load_include_lines(&source_path, copy_ignored_config.include.as_deref())?;

    // `--require-include` gate: when passed, copy nothing unless
    // `step.copy-ignored.include` is set or a `.worktreeinclude` file exists in
    // the source worktree. Checked before discovery so the `git ls-files
    // --ignored` traversal is skipped entirely when nothing copies.
    if require_include && include_lines.is_none() {
        if json_mode {
            let mut payload = serde_json::json!({
                "outcome": if dry_run { "planned" } else { "copied" },
                "dry_run": dry_run,
                "from": source_path,
                "to": dest_path,
                "reason": "require-include-no-worktreeinclude",
                "entries": Vec::<serde_json::Value>::new(),
            });
            if !dry_run {
                insert_empty_counts(&mut payload);
            }
            return print_json(&payload);
        } else {
            eprintln!(
                "{}",
                info_message(cformat!(
                    "Nothing copied — <bold>--require-include</> was passed but no <bold>.worktreeinclude</> exists"
                ))
            );
            eprintln!(
                "{}",
                hint_message(cformat!(
                    "Add a <underline>.worktreeinclude</> or set <underline>step.copy-ignored.include</> to select files, or drop <underline>--require-include</> to copy everything"
                ))
            );
        }
        return Ok(());
    }

    // `step.copy-ignored.reflink-only` gate: skip copying when the source and
    // destination cannot share extents via copy-on-write reflinks (e.g. ext4,
    // NTFS, or across mounts). Checked before discovery so `git ls-files
    // --ignored` is skipped when nothing will copy. On `--dry-run`, only
    // read-only checks run so dry-run never creates or removes probe files.
    let reflink_unsupported = if reflink_only {
        if dry_run {
            check_reflink_support_readonly(&source_path, &dest_path) == Some(false)
        } else {
            !supports_reflink(&source_path, &dest_path)?
        }
    } else {
        false
    };
    if reflink_unsupported {
        if json_mode {
            let mut payload = serde_json::json!({
                "outcome": if dry_run { "planned" } else { "copied" },
                "dry_run": dry_run,
                "from": source_path,
                "to": dest_path,
                "reason": "reflink-only-unsupported",
                "entries": Vec::<serde_json::Value>::new(),
            });
            if !dry_run {
                insert_empty_counts(&mut payload);
            }
            return print_json(&payload);
        } else {
            eprintln!(
                "{}",
                info_message(cformat!(
                    "Nothing copied — <bold>step.copy-ignored.reflink-only</> is enabled but copy-on-write reflinks are not supported here"
                ))
            );
            eprintln!(
                "{}",
                hint_message(cformat!(
                    "To copy in full instead, run <underline>wt step copy-ignored --config-set step.copy-ignored.reflink-only=false</>"
                ))
            );
        }
        return Ok(());
    }

    let entries_to_copy = list_and_filter_ignored_entries(
        &source_path,
        include_lines.as_deref(),
        &source_context,
        &worktree_paths,
        &copy_ignored_config.exclude,
    )?;

    if entries_to_copy.is_empty() {
        if json_mode {
            let mut payload = serde_json::json!({
                "outcome": if dry_run { "planned" } else { "copied" },
                "dry_run": dry_run,
                "from": source_path,
                "to": dest_path,
                "entries": Vec::<serde_json::Value>::new(),
            });
            if !dry_run {
                insert_empty_counts(&mut payload);
            }
            return print_json(&payload);
        } else {
            eprintln!("{}", info_message("No matching files to copy"));
            // A typo in a configured pattern selects nothing, and this is the
            // only place it shows.
            if copy_ignored_config.include.is_some() {
                eprintln!(
                    "{}",
                    hint_message(cformat!(
                        "<underline>step.copy-ignored.include</> selects files in place of <underline>.worktreeinclude</>; to view it, run <underline>wt config show</>"
                    ))
                );
            }
        }
        return Ok(());
    }

    let verbose = verbosity();

    if dry_run {
        // List only what a run would copy: without `--force`, a file the
        // destination already has stays as it is.
        let mut existing = 0;
        let mut remaining = Vec::new();
        for (src_entry, is_dir) in entries_to_copy {
            let relative = src_entry.strip_prefix(&source_path).unwrap_or(&src_entry);
            let dest_entry = dest_path.join(relative);
            let (copies, present) = preview_copy(&src_entry, &dest_entry, &dest_path, force)?;
            existing += present;
            if copies {
                remaining.push((src_entry, is_dir));
            }
        }
        let entries_to_copy = remaining;
        if json_mode {
            let entries = json_entries(&entries_to_copy, &source_path);
            let payload = serde_json::json!({
                "outcome": "planned",
                "dry_run": true,
                "from": source_path,
                "to": dest_path,
                "entries": entries,
            });
            return print_json(&payload);
        }
        if entries_to_copy.is_empty() {
            print_nothing("Nothing to copy", existing);
        } else {
            // The preview is primary output, so it goes to stdout.
            println!(
                "{}",
                info_message(format_entries("Would copy", &entries_to_copy, &source_path))
            );
            if existing > 0 {
                eprintln!("{}", info_message(format_existing(existing)));
            }
        }
        hint_existing(existing);
        return Ok(());
    }

    // Show entries in verbose mode (text only — JSON mode emits the full list at the end).
    if verbose >= 1 && !json_mode {
        eprintln!(
            "{}",
            info_message(format_entries("Copying", &entries_to_copy, &source_path))
        );
    }

    // `start` auto-detects the TTY; verbose/dry-run already print enough.
    let progress = if verbose >= 1 || json_mode {
        Progress::disabled()
    } else {
        Progress::start("Copying")
    };

    let copy_mode = if reflink_only {
        CopyMode::ReflinkOnly
    } else {
        CopyMode::Auto
    };

    let copying = (|| -> anyhow::Result<()> {
        for (src_entry, is_dir) in &entries_to_copy {
            let relative = src_entry
                .strip_prefix(&source_path)
                .unwrap_or(src_entry.as_path());
            let dest_entry = dest_path.join(relative);

            if *is_dir {
                // A pure copy deletes no source, so the skip count has nothing to guard.
                let _skipped = copy_dir_recursive_with_mode(
                    src_entry,
                    &dest_entry,
                    Some(&dest_path),
                    force,
                    copy_mode,
                    &progress,
                )
                .with_context(|| {
                    format!("copying directory {}", format_path_for_display(relative))
                })?;
            } else {
                if let Some(parent) = dest_entry.parent() {
                    // Before creating anything: a symlinked directory in the
                    // destination must not get directories made beyond it.
                    ensure_path_within_root(parent, &dest_path)?;
                    fs::create_dir_all(parent).with_context(|| {
                        format!(
                            "creating directory for {}",
                            format_path_for_display(relative)
                        )
                    })?;
                }
                copy_leaf_with_mode(
                    src_entry,
                    &dest_entry,
                    Some(&dest_path),
                    force,
                    copy_mode,
                    &progress,
                )?;
            }
        }
        Ok(())
    })();
    let (copied_count, copied_bytes) = progress.totals();
    let (reflinked, written) = progress.copy_split();
    let existing = progress.existing();
    progress.finish();

    if json_mode {
        // `entries` lists the top-level units selected for copy (files and
        // dirs), including any the destination already had. `files` counts the
        // actual leaves written (recursive + skipping the `existing` ones),
        // `bytes` sums their size, and `reflinked`/`written` split those leaves
        // by whether the filesystem shared the source's extents.
        // `insert_empty_counts` carries all five through the exits that copy
        // nothing, so a consumer never branches on a key's presence.
        let entries = json_entries(&entries_to_copy, &source_path);
        let payload = serde_json::json!({
            "outcome": "copied",
            "dry_run": false,
            "from": source_path,
            "to": dest_path,
            "entries": entries,
            "files": copied_count,
            "bytes": copied_bytes,
            "reflinked": reflinked,
            "written": written,
            "existing": existing,
        });
        print_json(&payload)?;
        return copying;
    } else {
        copying?;
        // Show summary
        if copied_count == 0 {
            print_nothing("Nothing copied", existing);
        } else {
            let file_word = if copied_count == 1 { "file" } else { "files" };
            eprintln!(
                "{}",
                success_message(format!(
                    "Copied {copied_count} {file_word} · {}",
                    format_bytes(copied_bytes)
                ))
                .append(&format_reflink_paren(reflinked, written))
            );
            if existing > 0 {
                eprintln!("{}", info_message(format_existing(existing)));
            }
        }
        hint_existing(existing);
    }

    Ok(())
}

/// The files a copy leaves alone because the destination already has them.
fn format_existing(existing: usize) -> String {
    let (word, verb) = if existing == 1 {
        ("file", "exists")
    } else {
        ("files", "exist")
    };
    format!("{existing} {word} already {verb} in the destination")
}

/// Say that a copy, or its preview, had nothing to do.
fn print_nothing(outcome: &str, existing: usize) {
    let reason = if existing > 0 {
        format!("; {}", format_existing(existing))
    } else {
        String::new()
    };
    eprintln!("{}", info_message(format!("{outcome}{reason}")));
}

/// Name the flag that replaces them, when there are any.
fn hint_existing(existing: usize) {
    if existing > 0 {
        eprintln!(
            "{}",
            hint_message(cformat!(
                "To overwrite existing files, pass <underline>--force</>"
            ))
        );
    }
}

/// Keep planned and completed JSON entry descriptions identical.
fn json_entries(entries: &[(PathBuf, bool)], source: &Path) -> Vec<serde_json::Value> {
    entries
        .iter()
        .map(|(path, is_dir)| {
            let relative = path.strip_prefix(source).unwrap_or(path);
            serde_json::json!({
                "path": relative.to_string_lossy(),
                "kind": if *is_dir { "dir" } else { "file" },
            })
        })
        .collect()
}

/// Shared entry list for the dry-run preview and verbose progress output.
fn format_entries(action: &str, entries: &[(PathBuf, bool)], source: &Path) -> String {
    let items: Vec<_> = entries
        .iter()
        .map(|(path, is_dir)| {
            let relative = path.strip_prefix(source).unwrap_or(path);
            let kind = if *is_dir { "dir" } else { "file" };
            format!("{} ({kind})", format_path_for_display(relative))
        })
        .collect();
    let word = if items.len() == 1 { "entry" } else { "entries" };
    format!(
        "{action} {} {word}:\n{}",
        items.len(),
        format_with_gutter(&items.join("\n"), None)
    )
}
