//! Worktree relocation logic for `wt step relocate`.
//!
//! This module moves worktrees to the paths the `worktree-path` template
//! gives them:
//!
//! ```text
//! gather_candidates() → Vec<RelocationCandidate>
//!         ↓
//! validate_candidates() → Vec<ValidatedCandidate>
//!         ↓
//! RelocationExecutor::new() → which candidates move; skips the rest
//!         ↓
//! executor.execute() → moves them, breaking cycles through staging
//! ```
//!
//! `RelocationExecutor` describes when a target counts as free.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use color_print::cformat;
use worktrunk::config::UserConfig;
use worktrunk::git::{
    ErrorExt, Repository, WorkingTree, WorktreeInfo, format_unresolved_conflicts,
    stop_fsmonitor_daemon,
};
use worktrunk::path::{canonicalize_with_parents, format_path_for_display, paths_match};
use worktrunk::styling::{
    eprintln, format_with_gutter, hint_message, info_message, println, progress_message,
    success_message, warning_message,
};

use super::backup;
use super::commit::{CommitGenerator, CommitOutcome, StageMode};
use super::worktree::compute_worktree_path;
use crate::output::{CommandFailure, CommandResult};

// ============================================================================
// Types representing each stage of the pipeline
// ============================================================================

/// A worktree that needs relocation (current path != expected path).
pub struct RelocationCandidate {
    pub wt: WorktreeInfo,
    pub expected_path: PathBuf,
}

impl RelocationCandidate {
    /// The branch name (guaranteed to exist for relocation candidates).
    pub fn branch(&self) -> &str {
        self.wt.branch.as_deref().unwrap()
    }
}

/// Result of gathering relocation candidates.
pub struct GatherResult {
    pub candidates: Vec<RelocationCandidate>,
    /// Branches whose `worktree-path` template failed to expand. Counted in
    /// the human-readable text output and surfaced as `skipped` entries with
    /// `reason: "template_error"` in JSON output.
    pub template_error_branches: Vec<String>,
}

/// A candidate that passed pre-checks: not locked, and either clean, committed
/// with `--commit`, or a dirty linked worktree that `git worktree move` carries.
pub struct ValidatedCandidate {
    pub wt: WorktreeInfo,
    pub expected_path: PathBuf,
    pub is_main: bool,
}

impl ValidatedCandidate {
    pub fn branch(&self) -> &str {
        self.wt.branch.as_deref().unwrap()
    }
}

/// Where the user's shell stands: its cwd and the pending worktree holding it.
#[derive(Clone, Copy)]
struct ShellPosition<'a> {
    cwd: &'a Path,
    index: usize,
}

/// A worktree that was successfully relocated.
#[derive(serde::Serialize)]
pub struct RelocatedEntry {
    pub branch: String,
    pub from: PathBuf,
    pub to: PathBuf,
}

/// A worktree that was skipped during validation or execution. `reason` is a
/// short stable identifier suitable for JSON / scripting (e.g. `"locked"`,
/// `"uncommitted"`, `"unmerged"`, `"target_blocked"`).
#[derive(serde::Serialize)]
pub struct SkippedEntry {
    pub branch: String,
    pub reason: &'static str,
}

/// Moves validated candidates to their targets.
///
/// `new` settles which candidates move before anything does. A candidate
/// moves only if its target is free once every moving linked worktree has left
/// its directory; the main worktree's directory never empties, since relocating
/// main checks its branch out elsewhere. Skipping one candidate keeps its
/// directory occupied, which can block another, so the check repeats until a
/// pass skips nothing. `execute` then moves each candidate that no pending
/// worktree is in the way of, and when every one left waits on another (a swap,
/// or a longer cycle), parks one in staging to break the cycle.
///
/// `git worktree move` into an existing directory moves inside it, so a
/// destination that exists anyway when its move comes up is never moved into.
///
/// Git commands route through `repo.worktree_at(path).run_command(...)` rather
/// than raw `Cmd::new("git").run()`. `Cmd::run()` returns `Ok(Output)` on
/// non-zero exit — only spawn errors travel through `?` — so raw `.run()`
/// would silently swallow a failed `git worktree move` / `git switch` and
/// let the caller print a false "Relocated ..." success message.
pub struct RelocationExecutor<'a> {
    repo: &'a Repository,
    pending: Vec<ValidatedCandidate>,
    /// Each candidate's directory now, canonical; a parked one's is in staging
    current: Vec<PathBuf>,
    /// Each candidate's target, canonical
    targets: Vec<PathBuf>,
    /// Candidates still to move, in candidate order
    left: Vec<usize>,
    /// Where `execute` parks a worktree to break a cycle, canonical
    staging: PathBuf,
    /// Per-branch records (used for JSON output and counting).
    pub relocated_entries: Vec<RelocatedEntry>,
    pub skipped_entries: Vec<SkippedEntry>,
}

impl RelocationExecutor<'_> {
    pub fn relocated_count(&self) -> usize {
        self.relocated_entries.len()
    }

    pub fn skipped_count(&self) -> usize {
        self.skipped_entries.len()
    }
}

// ============================================================================
// Phase 1: Gather candidates
// ============================================================================

/// Find worktrees that are not at their expected paths.
///
/// Returns candidates for relocation plus the branches whose path template
/// failed to render.
pub fn gather_candidates(
    repo: &Repository,
    config: &UserConfig,
    filter_branches: &[String],
) -> anyhow::Result<GatherResult> {
    // Get all worktrees, excluding prunable ones
    let worktrees: Vec<_> = repo
        .list_worktrees()?
        .iter()
        .filter(|wt| wt.prunable.is_none())
        .cloned()
        .collect();

    // Filter to the requested worktrees, if any. Each argument is a selector, so
    // it resolves the same way everywhere else. Every way an argument can fail to
    // land on a relocatable worktree is an error: dropping it instead leaves an
    // empty candidate list, which renders as "all worktrees are at expected
    // paths" — a success message for work that never happened.
    let worktrees: Vec<_> = if filter_branches.is_empty() {
        worktrees
    } else {
        let mut selected: Vec<WorktreeInfo> = Vec::new();
        for arg in filter_branches {
            let (path, _) = repo.require_worktree(arg)?;
            let Some(wt) = worktrees.iter().find(|wt| paths_match(&path, &wt.path)) else {
                // Resolved, but pruned out above: its directory or `.git` is
                // gone, so there is nothing to move.
                bail!(
                    "{}",
                    cformat!(
                        "Cannot relocate worktree @ {} — it is stale; to clear the entry, run <bold>wt step prune</>",
                        format_path_for_display(&path)
                    )
                );
            };
            if wt.branch.is_none() {
                bail!(
                    "{}",
                    cformat!(
                        "Cannot relocate detached worktree @ {} — the <bold>worktree-path</> template needs a branch name",
                        format_path_for_display(&path)
                    )
                );
            }
            if !selected.iter().any(|s| paths_match(&s.path, &wt.path)) {
                selected.push(wt.clone());
            }
        }
        selected
    };

    // Find mismatched worktrees
    let mut candidates = Vec::new();
    let mut template_error_branches: Vec<String> = Vec::new();

    for wt in worktrees {
        let Some(branch) = wt.branch.as_deref() else {
            continue; // Detached HEAD worktrees can't be relocated
        };

        match compute_worktree_path(repo, branch, config) {
            Ok(expected) => {
                // Check if paths differ (canonical comparison)
                let actual_canonical = wt.path.canonicalize().unwrap_or_else(|_| wt.path.clone());
                let expected_canonical =
                    expected.canonicalize().unwrap_or_else(|_| expected.clone());

                if actual_canonical != expected_canonical {
                    candidates.push(RelocationCandidate {
                        wt,
                        expected_path: expected,
                    });
                }
            }
            Err(e) => {
                // Template expansion failed - warn user so they can fix config
                eprintln!(
                    "{}",
                    warning_message(cformat!(
                        "Skipping <bold>{branch}</> due to template error:"
                    ))
                );
                // Render the styled diagnostic block (Display is just the short label).
                let rendered = e.render_diagnostic().unwrap_or_else(|| e.to_string());
                eprintln!("{rendered}");
                template_error_branches.push(branch.to_string());
            }
        }
    }

    Ok(GatherResult {
        candidates,
        template_error_branches,
    })
}

// ============================================================================
// Phase 2: Validate candidates
// ============================================================================

/// Result of validating candidates.
pub struct ValidationResult {
    pub validated: Vec<ValidatedCandidate>,
    pub skipped: Vec<SkippedEntry>,
    pub commits: Vec<RelocationCommit>,
}

/// A confirmed auto-commit, independent of whether its worktree later moves.
#[derive(serde::Serialize)]
pub struct RelocationCommit {
    pub branch: String,
    pub path: PathBuf,
    #[serde(flatten)]
    pub outcome: CommitOutcome,
}

/// Whether `git worktree move` refuses `worktree` for its submodules, by git's
/// own two tests: a directory for their repositories, which `git submodule
/// deinit` leaves behind, or a populated one that keeps its repository inside.
fn has_submodules(worktree: &WorkingTree<'_>) -> anyhow::Result<bool> {
    if worktree.git_dir()?.join("modules").is_dir() {
        return Ok(true);
    }
    worktree.has_populated_gitlink()
}

/// Check each candidate for locked/dirty state and optionally auto-commit.
///
/// Returns validated candidates ready for relocation. `project_append` is
/// the approved project-level append fragment added to each auto-commit
/// prompt. Resolved once upfront by the caller so per-worktree commits share
/// the same approved value rather than each running its own approval gate.
/// Confirmed auto-commits remain in the returned result if a later check or
/// commit fails; validation does not claim those worktrees have moved.
/// `dry_run` commits nothing, and passes what a real run would commit.
pub fn validate_candidates(
    repo: &Repository,
    config: &UserConfig,
    candidates: Vec<RelocationCandidate>,
    auto_commit: bool,
    repo_path: &Path,
    project_append: Option<&str>,
    dry_run: bool,
) -> CommandResult<ValidationResult> {
    let mut validated = Vec::new();
    let mut skipped: Vec<SkippedEntry> = Vec::new();
    let mut commits = Vec::new();

    let validation = (|| -> anyhow::Result<()> {
        for candidate in candidates {
            let branch = candidate.branch();

            // Check locked - always skip (user must unlock manually)
            if let Some(reason) = &candidate.wt.locked {
                let reason_text = if reason.is_empty() {
                    String::new()
                } else {
                    format!(": {reason}")
                };
                eprintln!(
                    "{}",
                    warning_message(cformat!("Skipping <bold>{branch}</> (locked{reason_text})"))
                );
                skipped.push(SkippedEntry {
                    branch: branch.to_string(),
                    reason: "locked",
                });
                continue;
            }

            let is_main = paths_match(&candidate.wt.path, repo_path);

            // `git worktree move` refuses a worktree with a populated
            // submodule. Finding out at the move would stop the run, with the
            // other half of a swap already parked in staging. The main worktree
            // isn't moved that way.
            let worktree = repo.worktree_at(&candidate.wt.path);
            if !is_main && has_submodules(&worktree)? {
                eprintln!(
                    "{}",
                    warning_message(cformat!(
                        "Skipping <bold>{branch}</> (git can't move a worktree with submodules)"
                    ))
                );
                skipped.push(SkippedEntry {
                    branch: branch.to_string(),
                    reason: "submodules",
                });
                continue;
            }

            // Check dirty.
            //
            // `git worktree move` carries modified-tracked and untracked files
            // along with the worktree, so for linked worktrees we don't need to
            // require a clean state. The main worktree is different: it can't be
            // moved with `git worktree move`, and the fallback path runs
            // `git switch <default-branch>` which refuses to switch over
            // uncommitted changes — so we still skip dirty main worktrees unless
            // `--commit` was passed.
            if worktree.is_dirty()? && (auto_commit || is_main) {
                if auto_commit {
                    // An unresolved conflict can't be committed by anyone until
                    // the user resolves it by hand — the same class of blocker as
                    // a locked worktree, so skip this one and carry on with the
                    // rest rather than failing the whole run. Checked before the
                    // progress line so nothing announces a commit that won't
                    // happen. `worktree.stage` below refuses the same state; this
                    // is the policy choice of skip over abort, not the guard.
                    let unmerged = worktree.unmerged_paths()?;
                    if !unmerged.is_empty() {
                        eprintln!(
                            "{}",
                            warning_message(cformat!(
                                "Skipping <bold>{branch}</> ({})",
                                format_unresolved_conflicts(unmerged.len())
                            ))
                        );
                        eprintln!("{}", format_with_gutter(&unmerged.join("\n"), None));
                        skipped.push(SkippedEntry {
                            branch: branch.to_string(),
                            reason: "unmerged",
                        });
                        continue;
                    }
                    if !dry_run {
                        eprintln!(
                            "{}",
                            progress_message(cformat!(
                                "Committing changes in <bold>{branch}</>..."
                            ))
                        );
                        // Stage all changes. `stage` refuses an unmerged index first —
                        // `git add -A` over an unresolved conflict would otherwise
                        // commit the `<<<<<<<` markers.
                        worktree.stage(StageMode::All)?;
                        // Commit using shared pipeline
                        let project_id = repo.project_identifier().ok();
                        let commit_config = config.commit_generation(project_id.as_ref());
                        let committed = CommitGenerator::new(&commit_config, project_append)
                            .commit_staged_changes(
                                &worktree,
                                false, // show_progress - already showing "Committing changes in..."
                                false, // show_no_squash_note
                                StageMode::All, // resolved staging mode applied above
                            );
                        let (outcome, error) = match committed {
                            Ok(outcome) => (Some(outcome), None),
                            Err(failure) => {
                                (failure.result.map(|result| *result), Some(failure.error))
                            }
                        };
                        if let Some(outcome) = outcome {
                            commits.push(RelocationCommit {
                                branch: branch.to_string(),
                                path: candidate.wt.path.clone(),
                                outcome,
                            });
                        }
                        if let Some(error) = error {
                            return Err(error);
                        }
                    }
                } else {
                    // is_main without --commit
                    eprintln!(
                        "{}",
                        warning_message(cformat!(
                            "Skipping <bold>{branch}</> (uncommitted changes in main worktree)"
                        ))
                    );
                    eprintln!(
                        "{}",
                        hint_message(cformat!(
                            "To auto-commit changes before relocating, use <underline>--commit</>"
                        ))
                    );
                    skipped.push(SkippedEntry {
                        branch: branch.to_string(),
                        reason: "uncommitted",
                    });
                    continue;
                }
            }

            validated.push(ValidatedCandidate {
                wt: candidate.wt,
                expected_path: candidate.expected_path,
                is_main,
            });
        }

        Ok(())
    })();
    let result = ValidationResult {
        validated,
        skipped,
        commits,
    };
    match validation {
        Ok(()) => Ok(result),
        Err(error) => Err(CommandFailure::with_result(error, result)),
    }
}

// ============================================================================
// Phase 3 & 4: Execute relocations
// ============================================================================

impl<'a> RelocationExecutor<'a> {
    /// Decide which candidates move, skipping the rest; with `clobber`, back
    /// up the plain paths in the way of those that move. `dry_run` backs up
    /// nothing.
    pub fn new(
        repo: &'a Repository,
        validated: Vec<ValidatedCandidate>,
        clobber: bool,
        dry_run: bool,
    ) -> anyhow::Result<Self> {
        let current: Vec<PathBuf> = validated
            .iter()
            .map(|c| canonicalize_with_parents(&c.wt.path))
            .collect();
        let targets: Vec<PathBuf> = validated
            .iter()
            .map(|c| canonicalize_with_parents(&c.expected_path))
            .collect();
        // Every registered worktree whose directory is there, including one
        // git lists as prunable because its `.git` file is gone.
        let registered: Vec<(PathBuf, String)> = repo
            .list_worktrees()?
            .iter()
            .filter(|wt| wt.path.exists())
            .map(|wt| {
                let branch = wt.branch.as_deref().unwrap_or("(detached)");
                (canonicalize_with_parents(&wt.path), branch.to_string())
            })
            .collect();
        let main_path = canonicalize_with_parents(repo.repo_path()?);

        let mut skipped_entries: Vec<SkippedEntry> = Vec::new();
        let mut moving: Vec<usize> = (0..validated.len()).collect();
        let leaving = loop {
            let leaving: Vec<&Path> = moving
                .iter()
                .filter(|&&i| !validated[i].is_main)
                .map(|&i| current[i].as_path())
                .collect();
            let mut kept: Vec<usize> = Vec::new();
            for &i in &moving {
                let target = &targets[i];
                // A worktree that stays inside this one would go along with it.
                let held = registered.iter().find(|(path, _)| {
                    !validated[i].is_main
                        && path != &current[i]
                        && path.starts_with(&current[i])
                        && !leaving.contains(&path.as_path())
                });
                let blocker = if let Some((_, inner)) = held {
                    let why = cformat!("contains worktree for <bold>{inner}</>");
                    Some((why, None, "contains_worktree"))
                } else if leaving.iter().any(|dir| target.starts_with(dir))
                    || !validated[i].expected_path.exists()
                {
                    None
                } else if let Some((path, occupant)) =
                    registered.iter().find(|(path, _)| path == target)
                {
                    if *path == main_path {
                        Some(("target is main worktree".into(), None, "target_is_worktree"))
                    } else if current.contains(path) {
                        let why =
                            cformat!("blocked by <bold>{occupant}</>, which can't be relocated");
                        Some((why, None, "target_blocked"))
                    } else {
                        let why = cformat!("target is worktree for <bold>{occupant}</>");
                        let hint = cformat!("Relocate or remove <underline>{occupant}</> first");
                        Some((why, Some(hint), "target_is_worktree"))
                    }
                } else if let Some((_, inner)) =
                    registered.iter().find(|(path, _)| path.starts_with(target))
                {
                    // `--clobber` would carry it into the backup, unregistered.
                    let why = cformat!("target contains worktree for <bold>{inner}</>");
                    Some((why, None, "target_contains_worktree"))
                } else if clobber {
                    None
                } else {
                    let path = format_path_for_display(&validated[i].expected_path);
                    let hint = cformat!(
                        "To back up blocking paths before relocating, use <underline>--clobber</>"
                    );
                    Some((
                        cformat!("path already exists @ {path}"),
                        Some(hint),
                        "target_blocked",
                    ))
                };
                // The first candidate free to take a target keeps it, as with
                // `fix/ui` and `fix-ui` under `{{ branch | sanitize }}`.
                let blocker = blocker.or_else(|| {
                    let first = kept.iter().find(|&&j| targets[j] == *target)?;
                    let first = validated[*first].branch();
                    let why = cformat!("same target as <bold>{first}</>");
                    Some((why, None, "target_occupied"))
                });
                let Some((why, hint, reason)) = blocker else {
                    kept.push(i);
                    continue;
                };
                let branch = validated[i].branch();
                let msg = cformat!("Skipping <bold>{branch}</> ({why})");
                eprintln!("{}", warning_message(msg));
                if let Some(hint) = hint {
                    eprintln!("{}", hint_message(hint));
                }
                skipped_entries.push(SkippedEntry {
                    branch: branch.to_string(),
                    reason,
                });
            }
            // A skipped worktree keeps its directory, which can block another.
            if kept.len() == moving.len() {
                break leaving;
            }
            moving = kept;
        };

        // What still stands at a moving candidate's target is a plain path,
        // which only `clobber` lets through. A backup name already taken is
        // never overwritten: the move falls back to the next free `-N` name.
        for &i in moving.iter().filter(|_| clobber && !dry_run) {
            let path = &validated[i].expected_path;
            if path.exists() && !leaving.iter().any(|dir| targets[i].starts_with(dir)) {
                let src = format_path_for_display(path);
                let backup_path = backup::back_up_clobbered_path_now(path)?;
                let dest = format_path_for_display(&backup_path);
                eprintln!("{}", progress_message(cformat!("Backed up {src} → {dest}")));
            }
        }

        Ok(Self {
            repo,
            pending: validated,
            current,
            targets,
            left: moving,
            staging: canonicalize_with_parents(&repo.wt_dir().join("staging/relocate")),
            relocated_entries: Vec::new(),
            skipped_entries,
        })
    }

    /// The moves `execute` would attempt, in candidate order.
    pub fn planned(&self) -> Vec<RelocatedEntry> {
        self.left
            .iter()
            .map(|&i| {
                let candidate = &self.pending[i];
                RelocatedEntry {
                    branch: candidate.branch().to_string(),
                    from: candidate.wt.path.clone(),
                    to: candidate.expected_path.clone(),
                }
            })
            .collect()
    }

    /// Move every candidate `new` kept.
    pub fn execute(&mut self, default_branch: &str, cwd: Option<&Path>) -> anyhow::Result<()> {
        let shell = cwd
            .map(|cwd| self.shell_position(cwd))
            .transpose()?
            .flatten();

        while !self.left.is_empty() {
            let ready = |&i: &usize| !self.left.iter().any(|&k| self.blocks(k, i));
            match self.left.iter().position(ready) {
                Some(pos) => {
                    let i = self.left.remove(pos);
                    self.move_worktree(i, default_branch, shell)?;
                }
                None => self.park()?,
            }
        }

        // Clean up the staging directory if empty
        let _ = std::fs::remove_dir(&self.staging);
        Ok(())
    }

    /// Whether pending worktree `k` is in `i`'s way, so must move first.
    fn blocks(&self, k: usize, i: usize) -> bool {
        let linked = !self.pending[k].is_main;
        let target = &self.targets[i];
        // Its directory is the target or holds it
        (linked && target.starts_with(&self.current[k]))
            || (k != i
                // It sits inside this directory and would go along with it
                && ((linked
                    && !self.pending[i].is_main
                    && self.current[k].starts_with(&self.current[i]))
                    // Its target holds this target, so must be there first
                    || target.starts_with(&self.targets[k])))
    }

    /// Every candidate left waits on another, so move one to staging, out of
    /// the others' way.
    fn park(&mut self) -> anyhow::Result<()> {
        // The deepest directory holds no other pending worktree to carry along.
        let i = self
            .left
            .iter()
            .copied()
            .filter(|&i| !self.pending[i].is_main && !self.current[i].starts_with(&self.staging))
            .min_by_key(|&i| std::cmp::Reverse(self.current[i].components().count()))
            .context("No worktree can move")?;
        let branch = self.pending[i].branch();
        let msg = cformat!("Moving <bold>{branch}</> to temporary location...");
        eprintln!("{}", progress_message(msg));

        // Prefix with the candidate index because sanitize_for_filename's
        // short hash can collide for distinct branch names.
        let safe_branch = worktrunk::path::sanitize_for_filename(branch);
        let staged = self.staging.join(format!("{i}-{safe_branch}"));
        self.require_free(i, &staged)?;
        self.git_move(i, &staged)?;
        self.current[i] = staged;
        Ok(())
    }

    /// Fail the run rather than let git move the candidate into an existing
    /// `dest`.
    fn require_free(&self, idx: usize, dest: &Path) -> anyhow::Result<()> {
        if dest.exists() {
            let branch = self.pending[idx].branch();
            let dest = format_path_for_display(dest);
            let here = format_path_for_display(&self.current[idx]);
            bail!(cformat!(
                "Cannot move <bold>{branch}</> to {dest} — path already exists; it stays @ {here}"
            ));
        }
        Ok(())
    }

    /// `git worktree move` the candidate from where it is now to `dest`,
    /// which the caller has seen doesn't exist: git would move into it.
    fn git_move(&self, idx: usize, dest: &Path) -> anyhow::Result<()> {
        let dest_display = format_path_for_display(dest);
        // `git worktree move` doesn't create leading directories, unlike
        // the `git worktree add` behind `wt switch --create`.
        dest.parent()
            .map(std::fs::create_dir_all)
            .transpose()
            .with_context(|| format!("Failed to create the parent of {dest_display}"))?;
        let src = self.current[idx].to_string_lossy();
        self.repo
            .worktree_at(self.repo.repo_path()?)
            .run_command(&["worktree", "move", &src, &dest.to_string_lossy()])
            .context("Failed to move worktree")?;
        // On Linux the daemon survives the move still watching the old path, so
        // `git status` misses edits and `wt remove` discards them as clean. Its
        // socket is in the git dir, which stays put, so it answers a stop from
        // `dest`. Stopping it before the move would let another `git status` at
        // the old path start a new one. Git starts another when next needed.
        stop_fsmonitor_daemon(&self.repo.worktree_at(dest));
        Ok(())
    }

    /// Find the pending worktree the user's shell stands in, if any.
    ///
    /// The owner is the worktree whose path is the longest prefix of `cwd`, so
    /// a shell inside a worktree nested under another (the
    /// `.worktrees/{{ branch }}` layout nests every linked worktree under the
    /// main one) belongs to the inner worktree, not the outer.
    fn shell_position<'c>(&self, cwd: &'c Path) -> anyhow::Result<Option<ShellPosition<'c>>> {
        let owner = self
            .repo
            .list_worktrees()?
            .iter()
            .map(|wt| wt.path.as_path())
            .filter(|path| cwd.starts_with(path))
            .max_by_key(|path| path.components().count());
        Ok(owner
            .and_then(|owner| self.pending.iter().position(|c| c.wt.path == owner))
            .map(|index| ShellPosition { cwd, index }))
    }

    /// Move a single worktree to its expected path.
    fn move_worktree(
        &mut self,
        idx: usize,
        default_branch: &str,
        shell: Option<ShellPosition<'_>>,
    ) -> anyhow::Result<()> {
        let branch = self.pending[idx].branch().to_string();
        let src_path = self.pending[idx].wt.path.clone();
        let dest_path = self.pending[idx].expected_path.clone();
        let dest_display = format_path_for_display(&dest_path);

        // Something reached the target after planning, such as a branch whose
        // target differs only in case on a case-insensitive filesystem. Skip
        // it, unless that strands it in staging or another move waits on it.
        if dest_path.exists()
            && !self.current[idx].starts_with(&self.staging)
            && !self.left.iter().any(|&j| self.blocks(idx, j))
        {
            let msg = cformat!("Skipping <bold>{branch}</> (path already exists @ {dest_display})");
            eprintln!("{}", warning_message(msg));
            self.skipped_entries.push(SkippedEntry {
                branch,
                reason: "target_occupied",
            });
            return Ok(());
        }
        self.require_free(idx, &dest_path)?;

        if self.pending[idx].is_main {
            self.move_main_worktree(idx, default_branch)?;
        } else {
            self.git_move(idx, &dest_path)?;
        }

        let src_display = format_path_for_display(&src_path);
        let msg = cformat!("Relocated <bold>{branch}</>: {src_display} → {dest_display}");
        eprintln!("{}", success_message(msg));

        self.relocated_entries.push(RelocatedEntry {
            branch,
            from: src_path.clone(),
            to: dest_path.clone(),
        });
        follow_shell(shell, idx, &src_path, &dest_path)?;
        Ok(())
    }

    /// Main worktree can't use `git worktree move`; must create new + switch.
    ///
    /// If `worktree add` fails after the initial switch, the main worktree
    /// is left on `default_branch` rather than the original branch — the user
    /// can recover with `git switch -`. Restoring it here would be best-effort
    /// (no error surface) and the failure modes for `worktree add` (invalid
    /// path, branch already checked out elsewhere) are clear enough that the
    /// user knows what to do.
    fn move_main_worktree(&mut self, idx: usize, default_branch: &str) -> anyhow::Result<()> {
        let candidate = &self.pending[idx];
        let branch = candidate.branch();

        let msg = cformat!("Switching main worktree to <bold>{default_branch}</>...");
        eprintln!("{}", progress_message(msg));

        let main_wt = self.repo.worktree_at(self.repo.repo_path()?);

        main_wt
            .run_command(&["switch", "--end-of-options", default_branch])
            .with_context(|| format!("Failed to switch to default branch '{default_branch}'"))?;

        let dest = candidate.expected_path.to_string_lossy();
        main_wt
            .run_command(&["worktree", "add", "--end-of-options", &dest, branch])
            .context("Failed to create worktree for main relocation")?;

        Ok(())
    }
}

/// Send the shell to the worktree's new path if it stood in the worktree that
/// just moved from `src_path` to `dest_path`, preserving its subdirectory
/// position via the same helper as `switch`/`remove` so every path-switching
/// command behaves identically.
fn follow_shell(
    shell: Option<ShellPosition<'_>>,
    index: usize,
    src_path: &Path,
    dest_path: &Path,
) -> anyhow::Result<()> {
    let Some(shell) = shell.filter(|shell| shell.index == index) else {
        return Ok(());
    };
    let cd_target =
        crate::output::handlers::resolve_subdir_in_target(dest_path, Some(src_path), shell.cwd);
    crate::output::change_directory(cd_target)?;
    if crate::output::retired_shell_wrapper_active() {
        eprintln!(
            "{}",
            warning_message("Cannot change directory — shell wrapper is out of date")
        );
        crate::output::print_outdated_shell_wrapper_hint_once();
    }
    Ok(())
}

// ============================================================================
// Display helpers
// ============================================================================

/// Show dry-run preview of relocations.
pub fn show_dry_run_preview(planned: &[RelocatedEntry]) {
    // Dry-run preview is the command's answer (the relocations that would
    // happen), so it goes to stdout — see /writing-user-outputs.
    println!(
        "{}",
        info_message(format!(
            "{} worktree{} would be relocated:",
            planned.len(),
            if planned.len() == 1 { "" } else { "s" }
        ))
    );

    let preview_lines: Vec<String> = planned
        .iter()
        .map(|entry| {
            let branch = &entry.branch;
            let src_display = format_path_for_display(&entry.from);
            let dest_display = format_path_for_display(&entry.to);
            cformat!("<bold>{branch}</>: {src_display} → {dest_display}")
        })
        .collect();
    println!("{}", format_with_gutter(&preview_lines.join("\n"), None));
}

/// Show summary of relocations performed.
///
/// Only called after validation produced at least one candidate, so
/// `relocated + skipped >= 1` always — each candidate either moves or is skipped.
pub fn show_summary(relocated: usize, skipped: usize) {
    eprintln!();
    let plural = |n: usize| if n == 1 { "worktree" } else { "worktrees" };
    let msg = if skipped == 0 {
        format!("Relocated {relocated} {}", plural(relocated))
    } else {
        format!(
            "Relocated {relocated} {}, skipped {skipped} {}",
            plural(relocated),
            plural(skipped)
        )
    };
    // Success when worktrees moved; info when only skips (no change made).
    if relocated > 0 {
        eprintln!("{}", success_message(msg));
    } else {
        eprintln!("{}", info_message(msg));
    }
}

/// Show message when no relocations are needed.
pub fn show_no_relocations_needed(template_errors: usize) {
    if template_errors == 0 {
        eprintln!("{}", info_message("All worktrees are at expected paths"));
    } else {
        eprintln!(
            "{}",
            info_message(format!(
                "No relocations performed; {} skipped due to template error{}",
                template_errors,
                if template_errors == 1 { "" } else { "s" }
            ))
        );
    }
}

/// Show message when validation, or a dry run, skipped every candidate.
///
/// At least one candidate exists by then, so `skipped >= 1` always.
pub fn show_all_skipped(skipped: usize) {
    eprintln!();
    eprintln!(
        "{}",
        info_message(format!(
            "Skipped {skipped} worktree{}",
            if skipped == 1 { "" } else { "s" }
        ))
    );
}
