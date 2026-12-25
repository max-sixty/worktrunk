//! `wt step copy-ignored` — copy gitignored files matching
//! `step.copy-ignored.include` or `.worktreeinclude`.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use color_print::cformat;
use worktrunk::copy::{
    CopyMode, check_reflink_support_readonly, copy_dir_recursive_with_mode, copy_leaf_with_mode,
    ensure_path_within_root, supports_reflink,
};
use worktrunk::git::{Repository, git_path_from_bytes, path_dir_name};
use worktrunk::path::format_path_for_display;
use worktrunk::progress::{Progress, format_bytes, format_reflink_paren};
use worktrunk::styling::{
    eprintln, format_with_gutter, hint_message, info_message, println, success_message, verbosity,
    warning_message,
};

use crate::output::print_json;

use super::shared::{
    list_and_filter_ignored_entries, load_include_lines, resolve_copy_ignored_config,
};

/// Add the four counts a result payload reports, all zero, to an exit that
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
    for key in ["files", "bytes", "reflinked", "written"] {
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

    let mut entries_to_copy = list_and_filter_ignored_entries(
        &source_path,
        include_lines.as_deref(),
        &source_context,
        &worktree_paths,
        &copy_ignored_config.exclude,
    )?;

    // A file ignored in the source can be tracked in the destination, whose
    // branch may hold changes to it that exist nowhere else. `--force` replaces
    // what is there, so it leaves out every path the destination tracks.
    let mut kept: BTreeSet<PathBuf> = BTreeSet::new();
    if force {
        let tracked = TrackedPaths::load(&repo, &dest_path)?;
        let mut entries = Vec::new();
        for (src_entry, is_dir) in entries_to_copy {
            let relative = src_entry.strip_prefix(&source_path).unwrap_or(&src_entry);
            // An ancestor is tracked when it is a submodule, a symlink, or a file
            // where the source has a directory.
            if relative
                .ancestors()
                .any(|path| tracked.contains(&dest_path.join(path)))
            {
                kept.insert(relative.to_path_buf());
                continue;
            }
            if is_dir {
                tracked.collect_below(&src_entry, &dest_path, relative, &mut kept)?;
            }
            entries.push((src_entry, is_dir));
        }
        entries_to_copy = entries;
    }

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
            warn_kept(&kept);
            return print_json(&payload);
        } else if !kept.is_empty() {
            warn_kept(&kept);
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
        warn_kept(&kept);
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
        // The preview is primary output, so it goes to stdout.
        println!(
            "{}",
            info_message(format_entries("Would copy", &entries_to_copy, &source_path))
        );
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
                    &|path| kept.contains(path.strip_prefix(&dest_path).unwrap_or(path)),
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
                if let Some((bytes, data)) =
                    copy_leaf_with_mode(src_entry, &dest_entry, Some(&dest_path), force, copy_mode)?
                {
                    progress.record(bytes, data);
                }
            }
        }
        Ok(())
    })();
    let (copied_count, copied_bytes) = progress.totals();
    let (reflinked, written) = progress.copy_split();
    progress.finish();
    warn_kept(&kept);

    if json_mode {
        // `entries` mirrors dry-run: the top-level units selected for copy
        // (files and dirs). `files` counts the actual leaves written
        // (recursive + skipping pre-existing files), `bytes` sums their size,
        // and `reflinked`/`written` split those leaves by whether the
        // filesystem shared the source's extents. `insert_empty_counts` carries
        // all four through the exits that copy nothing, so a consumer never
        // branches on a key's presence.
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
        });
        print_json(&payload)?;
        return copying;
    } else {
        copying?;
        // Show summary
        let file_word = if copied_count == 1 { "file" } else { "files" };
        eprintln!(
            "{}",
            success_message(format!(
                "Copied {copied_count} {file_word} · {}",
                format_bytes(copied_bytes)
            ))
            .append(&format_reflink_paren(reflinked, written))
        );
    }

    Ok(())
}

/// The paths a worktree's index holds, by real path, so a tracked file is found
/// through a symlinked directory too.
struct TrackedPaths {
    paths: HashSet<PathBuf>,
    /// Git's `core.ignoreCase`, which it sets for a filesystem where two
    /// spellings name one file. The index, the disk and the source can then each
    /// have their own, so they are compared in lower case.
    ignore_case: bool,
}

impl TrackedPaths {
    fn load(repo: &Repository, root: &Path) -> anyhow::Result<Self> {
        let mut tracked = Self {
            paths: HashSet::new(),
            ignore_case: repo.config_bool("core.ignorecase")?,
        };
        let root = dunce::canonicalize(root)?;
        let listed = repo
            .worktree_at(root.clone())
            .run_command_bytes(&["ls-files", "-z"])?;
        for path in listed.split(|byte| *byte == 0).filter(|p| !p.is_empty()) {
            let path = tracked.fold(root.join(git_path_from_bytes(path)?));
            tracked.paths.insert(path);
        }
        Ok(tracked)
    }

    fn fold(&self, path: PathBuf) -> PathBuf {
        if self.ignore_case {
            PathBuf::from(path.to_string_lossy().to_lowercase())
        } else {
            path
        }
    }

    /// Whether `path` is tracked and on disk. One that is missing has nothing to
    /// lose, so the copy restores it as it does without `--force`.
    fn contains(&self, path: &Path) -> bool {
        // The real path of a symlink is the link itself.
        let real = match (path.is_symlink(), path.parent(), path.file_name()) {
            (true, Some(parent), Some(name)) => {
                dunce::canonicalize(parent).map(|parent| parent.join(name))
            }
            _ => dunce::canonicalize(path),
        };
        real.is_ok_and(|real| self.paths.contains(&self.fold(real)))
    }

    /// Add to `kept` each path below `relative` that copying the directory
    /// `src` to it in `dest_root` would replace although it is tracked.
    fn collect_below(
        &self,
        src: &Path,
        dest_root: &Path,
        relative: &Path,
        kept: &mut BTreeSet<PathBuf>,
    ) -> anyhow::Result<()> {
        if !dest_root.join(relative).is_dir() {
            return Ok(());
        }
        let entries = match fs::read_dir(src) {
            Ok(entries) => entries,
            // A build running in the source can remove it meanwhile.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(anyhow::Error::from(error).context(format!(
                    "reading directory {}",
                    format_path_for_display(src)
                )));
            }
        };
        for entry in entries {
            let entry = entry?;
            let path = relative.join(entry.file_name());
            if self.contains(&dest_root.join(&path)) {
                kept.insert(path);
            } else if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                self.collect_below(&entry.path(), dest_root, &path, kept)?;
            }
        }
        Ok(())
    }
}

/// Name the paths `--force` left alone because the destination tracks them.
fn warn_kept(kept: &BTreeSet<PathBuf>) {
    if kept.is_empty() {
        return;
    }
    let word = if kept.len() == 1 { "path" } else { "paths" };
    eprintln!(
        "{}",
        warning_message(format!(
            "Not overwriting {} {word} tracked in the destination:",
            kept.len()
        ))
    );
    let paths: Vec<_> = kept
        .iter()
        .map(|path| format_path_for_display(path))
        .collect();
    eprintln!("{}", format_with_gutter(&paths.join("\n"), None));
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A build can delete a source directory during the copy, which leaves
    /// nothing to look through. Any other failure stops the copy, since it can
    /// hide a tracked file.
    #[test]
    fn collect_below_fails_unless_the_source_is_gone() {
        let dir = worktrunk::testing::test_tempdir();
        fs::create_dir(dir.path().join("dest")).unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "").unwrap();
        let tracked = TrackedPaths {
            paths: HashSet::new(),
            ignore_case: false,
        };
        let collect = |src: &Path| {
            tracked.collect_below(src, dir.path(), Path::new("dest"), &mut BTreeSet::new())
        };

        collect(&dir.path().join("gone")).unwrap();
        let error = collect(&file).unwrap_err();
        assert!(error.to_string().starts_with("reading directory "));
    }
}
