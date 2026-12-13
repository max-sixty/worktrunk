//! Worktree relocation logic for `wt step relocate`.
//!
//! This module implements the algorithm for moving worktrees to their expected
//! paths based on the `worktree-path` template. It handles:
//!
//! - Simple relocations (target is empty)
//! - Swap/cycle scenarios (worktrees occupy each other's targets)
//! - Blocked targets (non-worktree paths, with optional `--clobber`)
//! - Main worktree special handling (can't use `git worktree move`)
//! - Nested targets: a destination inside another linked worktree's current
//!   directory waits for that worktree to move away, and is skipped if it
//!   won't; missing parent directories are created only after that check
//!
//! The algorithm uses explicit types to represent each stage of the pipeline:
//!
//! ```text
//! gather_candidates() → Vec<RelocationCandidate>
//!         ↓
//! validate_candidates() → Vec<ValidatedCandidate>
//!         ↓
//! RelocationExecutor::new() → executor with dependency graph
//!         ↓
//! executor.execute() → performs moves in topological order
//! ```

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use color_print::cformat;
use worktrunk::config::UserConfig;
use worktrunk::git::{ErrorExt, Repository, WorktreeInfo, format_unresolved_conflicts};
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

/// Tracks a worktree temporarily moved to break a cycle.
struct TempRelocation {
    index: usize,
    temp_path: PathBuf,
    original_path: PathBuf,
}

/// Whether a destination lies inside another linked worktree's directory.
///
/// Moving a worktree inside another hides it in that worktree's tree: when the
/// outer one moves or is removed, the inner one's files go with it and git
/// lists the inner one as prunable. The main worktree is no such container —
/// its directory never moves, and the `.worktrees/{{ branch }}` layout nests
/// every linked worktree under it.
enum Containment {
    /// No other worktree's directory encloses the destination.
    Clear,
    /// Only pending worktrees that haven't moved yet enclose it; it may clear
    /// once they move.
    Pending,
    /// A worktree that will stay where it is encloses it; holds that
    /// worktree's branch, or `None` when detached.
    Fixed(Option<String>),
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

/// Executes relocations in dependency order, handling cycles via temp moves.
///
/// Git commands route through `repo.worktree_at(path).run_command(...)` rather
/// than raw `Cmd::new("git").run()`. `Cmd::run()` returns `Ok(Output)` on
/// non-zero exit — only spawn errors travel through `?` — so raw `.run()`
/// would silently swallow a failed `git worktree move` / `git switch` and
/// let the caller print a false "Relocated ..." success message.
pub struct RelocationExecutor<'a> {
    repo: &'a Repository,
    pending: Vec<ValidatedCandidate>,
    /// Maps canonical current path → index in pending (for cycle detection)
    current_locations: HashMap<PathBuf, usize>,
    /// Indices blocked by external factors
    blocked: HashSet<usize>,
    /// Indices already moved (directly or to temp)
    moved: HashSet<usize>,
    /// Worktrees moved to temp location, awaiting final move
    temp_relocated: Vec<TempRelocation>,
    /// Temp directory for cycle breaking
    temp_dir: PathBuf,
    /// Where each pending worktree's directory sits now, by index in pending:
    /// its original path, its temp path, or its destination once moved. The
    /// main worktree's directory never moves, so it holds `None` until its
    /// branch lands in a new linked worktree at the destination.
    positions: Vec<Option<PathBuf>>,
    /// Linked worktrees outside the relocation, with their branches. They stay
    /// put, so a destination inside one stays inside it.
    stationary: Vec<(PathBuf, Option<String>)>,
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

/// Check each candidate for locked/dirty state and optionally auto-commit.
///
/// Returns validated candidates ready for relocation. `project_append` is
/// the approved project-level append fragment added to each auto-commit
/// prompt. Resolved once upfront by the caller so per-worktree commits share
/// the same approved value rather than each running its own approval gate.
/// Confirmed auto-commits remain in the returned result if a later check or
/// commit fails; validation does not claim those worktrees have moved.
pub fn validate_candidates(
    repo: &Repository,
    config: &UserConfig,
    candidates: Vec<RelocationCandidate>,
    auto_commit: bool,
    repo_path: &Path,
    project_append: Option<&str>,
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

            // Check dirty.
            //
            // `git worktree move` carries modified-tracked and untracked files
            // along with the worktree, so for linked worktrees we don't need to
            // require a clean state. The main worktree is different: it can't be
            // moved with `git worktree move`, and the fallback path runs
            // `git switch <default-branch>` which refuses to switch over
            // uncommitted changes — so we still skip dirty main worktrees unless
            // `--commit` was passed.
            let worktree = repo.worktree_at(&candidate.wt.path);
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
                    eprintln!(
                        "{}",
                        progress_message(cformat!("Committing changes in <bold>{branch}</>..."))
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
                        Err(failure) => (failure.result.map(|result| *result), Some(failure.error)),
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
    /// Create executor and classify targets (handling blockers with optional clobber).
    pub fn new(
        repo: &'a Repository,
        validated: Vec<ValidatedCandidate>,
        clobber: bool,
    ) -> anyhow::Result<Self> {
        let temp_dir = repo.wt_dir().join("staging/relocate");

        // Build map of current locations for cycle detection
        let mut current_locations: HashMap<PathBuf, usize> = HashMap::new();
        for (i, candidate) in validated.iter().enumerate() {
            let canonical = candidate
                .wt
                .path
                .canonicalize()
                .unwrap_or_else(|_| candidate.wt.path.clone());
            current_locations.insert(canonical, i);
        }

        let positions = validated
            .iter()
            .map(|c| (!c.is_main).then(|| c.wt.path.clone()))
            .collect();
        let repo_path = repo.repo_path()?;
        let stationary = repo
            .list_worktrees()?
            .iter()
            .filter(|wt| !paths_match(&wt.path, repo_path))
            .filter(|wt| !validated.iter().any(|c| paths_match(&c.wt.path, &wt.path)))
            .map(|wt| (wt.path.clone(), wt.branch.clone()))
            .collect();

        let mut blocked: HashSet<usize> = HashSet::new();
        let mut skipped_entries: Vec<SkippedEntry> = Vec::new();

        // Classify targets and handle blockers
        for (i, candidate) in validated.iter().enumerate() {
            let expected_path = &candidate.expected_path;

            if !expected_path.exists() {
                continue; // Target is empty, no blocker
            }

            let canonical_target = expected_path
                .canonicalize()
                .unwrap_or_else(|_| expected_path.clone());

            if current_locations.contains_key(&canonical_target) {
                // Target is another worktree we're moving - handle via dependency graph
                continue;
            }

            // Target exists but is NOT a worktree we're moving
            let branch = candidate.branch();

            // SAFETY: Never clobber an existing worktree - that would corrupt git metadata
            if let Some((_, occupant_branch)) = repo.worktree_at_path(expected_path)? {
                let occupant_name = occupant_branch.as_deref().unwrap_or("(detached)");
                let msg = cformat!(
                    "Skipping <bold>{branch}</> (target is worktree for <bold>{occupant_name}</>)"
                );
                eprintln!("{}", warning_message(msg));
                let hint = cformat!("Relocate or remove <underline>{occupant_name}</> first");
                eprintln!("{}", hint_message(hint));
                blocked.insert(i);
                skipped_entries.push(SkippedEntry {
                    branch: branch.to_string(),
                    reason: "target_is_worktree",
                });
                continue;
            }

            if clobber {
                // Atomically move the blocker aside to a timestamped backup.
                // A backup name already taken is never overwritten — the move
                // falls back to the next free `-N` name.
                let src = format_path_for_display(expected_path);
                let backup_path = backup::back_up_clobbered_path_now(expected_path)?;
                let dest = format_path_for_display(&backup_path);
                eprintln!("{}", progress_message(cformat!("Backed up {src} → {dest}")));
            } else {
                let blocked_path = format_path_for_display(expected_path);
                let msg =
                    cformat!("Skipping <bold>{branch}</> (path already exists @ {blocked_path})");
                eprintln!("{}", warning_message(msg));
                eprintln!(
                    "{}",
                    hint_message(cformat!(
                        "To back up blocking paths before relocating, use <underline>--clobber</>"
                    ))
                );
                blocked.insert(i);
                skipped_entries.push(SkippedEntry {
                    branch: branch.to_string(),
                    reason: "target_blocked",
                });
            }
        }

        Ok(Self {
            repo,
            pending: validated,
            current_locations,
            blocked,
            moved: HashSet::new(),
            temp_relocated: Vec::new(),
            temp_dir,
            positions,
            stationary,
            relocated_entries: Vec::new(),
            skipped_entries,
        })
    }

    /// Execute all relocations in dependency order.
    pub fn execute(&mut self, default_branch: &str, cwd: Option<&Path>) -> anyhow::Result<()> {
        let shell = cwd
            .map(|cwd| self.shell_position(cwd))
            .transpose()?
            .flatten();

        // Process until all pending are moved or in temp
        loop {
            let mut made_progress = false;

            // Find worktrees whose target is now empty
            for i in 0..self.pending.len() {
                if self.moved.contains(&i) || self.blocked.contains(&i) {
                    continue;
                }

                match self.containment(i) {
                    Containment::Clear => {}
                    // Wait for the enclosing worktree to move away.
                    Containment::Pending => continue,
                    Containment::Fixed(occupant) => {
                        let branch = self.pending[i].branch().to_string();
                        let occupant = occupant.as_deref().unwrap_or("(detached)");
                        let msg = cformat!(
                            "Skipping <bold>{branch}</> (target is inside worktree for <bold>{occupant}</>)"
                        );
                        eprintln!("{}", warning_message(msg));
                        self.blocked.insert(i);
                        self.skipped_entries.push(SkippedEntry {
                            branch,
                            reason: "target_inside_worktree",
                        });
                        made_progress = true;
                        continue;
                    }
                }

                match self.is_target_empty(i) {
                    Some(true) => {
                        self.move_worktree(i, default_branch, shell)?;
                        made_progress = true;
                    }
                    Some(false) => {
                        // Target occupied by another pending worktree. If that
                        // occupant is itself blocked it will never vacate, so
                        // this worktree can never reach its target either —
                        // propagate the block. Leaving it for `break_cycle`
                        // would temp-move it and then fail to finalize into the
                        // still-occupied path, stranding it in the staging dir.
                        if let Some(occupant_idx) = self.blocked_occupant(i) {
                            let branch = self.pending[i].branch().to_string();
                            let occupant = self.pending[occupant_idx].branch().to_string();
                            let msg = cformat!(
                                "Skipping <bold>{branch}</> (blocked by <bold>{occupant}</>, which can't be relocated)"
                            );
                            eprintln!("{}", warning_message(msg));
                            self.blocked.insert(i);
                            self.skipped_entries.push(SkippedEntry {
                                branch,
                                reason: "target_blocked",
                            });
                            made_progress = true;
                        }
                        // Otherwise the occupant is still pending and may yet
                        // move (or forms a cycle `break_cycle` resolves).
                    }
                    None => {
                        // Target blocked by something untracked: a path a
                        // later move created as its parent, a TOCTOU race, or
                        // a same-target conflict. Counting the skip as
                        // progress lets the next pass propagate it to a
                        // worktree waiting on this one, before `break_cycle`
                        // would park that worktree in staging for good.
                        let branch = self.pending[i].branch();
                        let blocked_path = format_path_for_display(&self.pending[i].expected_path);
                        let msg = cformat!(
                            "Skipping <bold>{branch}</> (path already exists @ {blocked_path})"
                        );
                        eprintln!("{}", warning_message(msg));
                        self.blocked.insert(i);
                        self.skipped_entries.push(SkippedEntry {
                            branch: branch.to_string(),
                            reason: "target_occupied",
                        });
                        made_progress = true;
                    }
                }
            }

            if made_progress {
                continue;
            }

            // No progress - break a cycle by moving one worktree to temp
            if !self.break_cycle()? {
                break; // All done
            }
        }

        // Move temp-relocated worktrees to final destinations
        self.finalize_temp_relocations(shell)?;

        // Clean up temp directory if empty
        if self.temp_dir.exists() {
            let _ = std::fs::remove_dir(&self.temp_dir);
        }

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

    /// Whether `idx`'s destination lies strictly inside another linked
    /// worktree's directory, judged by where each worktree sits at this point
    /// in the relocation.
    fn containment(&self, idx: usize) -> Containment {
        let dest = canonicalize_with_parents(&self.pending[idx].expected_path);
        if let Some((_, branch)) = self
            .stationary
            .iter()
            .find(|(path, _)| encloses(path, &dest))
        {
            return Containment::Fixed(branch.clone());
        }
        let mut waiting = false;
        for i in self.pending_enclosing(idx) {
            if self.moved.contains(&i) || self.blocked.contains(&i) {
                return Containment::Fixed(Some(self.pending[i].branch().to_string()));
            }
            waiting = true;
        }
        if waiting {
            Containment::Pending
        } else {
            Containment::Clear
        }
    }

    /// Indices of the other pending worktrees whose directory, where it sits
    /// now, strictly encloses `idx`'s destination.
    fn pending_enclosing(&self, idx: usize) -> impl Iterator<Item = usize> + '_ {
        let dest = canonicalize_with_parents(&self.pending[idx].expected_path);
        self.positions
            .iter()
            .enumerate()
            .filter(move |&(i, position)| {
                i != idx && position.as_deref().is_some_and(|p| encloses(p, &dest))
            })
            .map(|(i, _)| i)
    }

    /// Check if target path is empty (not occupied by a pending worktree).
    ///
    /// Returns:
    /// - `Some(true)` if target doesn't exist
    /// - `Some(false)` if target is occupied by another pending worktree
    /// - `None` if target is unexpectedly blocked (not in our tracking)
    ///
    /// A path that exists after its tracked occupant moved holds something
    /// else, such as a parent directory a later move created. `git worktree
    /// move` into an existing directory moves the worktree inside it, so that
    /// counts as blocked.
    fn is_target_empty(&self, idx: usize) -> Option<bool> {
        let expected = &self.pending[idx].expected_path;

        if !expected.exists() {
            return Some(true);
        }

        let canonical = expected.canonicalize().unwrap_or_else(|_| expected.clone());

        // Check if it's a worktree we're tracking
        self.current_locations
            .get(&canonical)
            .filter(|occupant_idx| !self.moved.contains(occupant_idx))
            .map(|_| false)
    }

    /// If `idx`'s target is occupied by a worktree we've already classified as
    /// blocked (it will never vacate), return that occupant's index.
    ///
    /// A dependent whose occupant is blocked can never reach its target, so it
    /// must be blocked too rather than handed to `break_cycle`. `break_cycle`
    /// assumes "no progress ⟹ a cycle," temp-moves the dependent into the
    /// staging dir, and `finalize_temp_relocations` then fails moving it into
    /// the still-occupied target — erroring out and stranding the worktree in
    /// staging.
    fn blocked_occupant(&self, idx: usize) -> Option<usize> {
        // The sole caller reaches here from `is_target_empty`'s `Some(false)`
        // arm, which already established the target exists and is a tracked
        // worktree — so no existence guard is needed. If the path were somehow
        // gone, `canonicalize` falls back to the raw path, which won't match a
        // canonical key, and `get` returns `None`.
        let expected = &self.pending[idx].expected_path;
        let canonical = expected.canonicalize().unwrap_or_else(|_| expected.clone());
        self.current_locations
            .get(&canonical)
            .copied()
            .filter(|occupant_idx| self.blocked.contains(occupant_idx))
    }

    /// Move a single worktree to its expected path.
    fn move_worktree(
        &mut self,
        idx: usize,
        default_branch: &str,
        shell: Option<ShellPosition<'_>>,
    ) -> anyhow::Result<()> {
        // Extract data we need before any mutable borrows
        let branch = self.pending[idx].branch().to_string();
        let is_main = self.pending[idx].is_main;
        let src_path = self.pending[idx].wt.path.clone();
        let dest_path = self.pending[idx].expected_path.clone();

        let src_display = format_path_for_display(&src_path);
        let dest_display = format_path_for_display(&dest_path);

        if is_main {
            self.move_main_worktree(idx, default_branch)?;
        } else {
            create_parent_dir(&dest_path)?;
            let src = src_path.to_string_lossy();
            let dest = dest_path.to_string_lossy();
            self.repo
                .worktree_at(self.repo.repo_path()?)
                .run_command(&["worktree", "move", &src, &dest])
                .context("Failed to move worktree")?;
        }

        let msg = cformat!("Relocated <bold>{branch}</>: {src_display} → {dest_display}");
        eprintln!("{}", success_message(msg));

        self.moved.insert(idx);
        self.positions[idx] = Some(dest_path.clone());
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

    /// Break a cycle by moving one worktree to a temp location.
    ///
    /// Returns `true` if a worktree was moved to temp, `false` if no cycles remain.
    fn break_cycle(&mut self) -> anyhow::Result<bool> {
        // Find a non-main worktree to temp-move (git worktree move can't move
        // main). Skip one waiting for an enclosing worktree to leave: that's
        // not a cycle, and from the temp location it could only return into
        // the same enclosure.
        let remaining = || {
            (0..self.pending.len())
                .filter(|&i| !self.moved.contains(&i) && !self.blocked.contains(&i))
        };
        let cycle_idx = remaining()
            .filter(|&i| matches!(self.containment(i), Containment::Clear))
            .find(|&i| !self.pending[i].is_main);

        // Every remaining worktree waits on an enclosing one — say `x` sits
        // where `y`'s target nests and `y` where `x`'s does. Temp-moving an
        // enclosing worktree (always linked) frees the target nested in it.
        // Any enclosing worktree still here is pending: one that moved or was
        // skipped would have got its nested dependent skipped already.
        let cycle_idx =
            cycle_idx.or_else(|| remaining().find_map(|i| self.pending_enclosing(i).next()));

        // Fallback to any remaining (shouldn't happen in practice)
        let cycle_idx = cycle_idx.or_else(|| {
            (0..self.pending.len())
                .find(|&i| !self.moved.contains(&i) && !self.blocked.contains(&i))
        });

        let Some(i) = cycle_idx else {
            return Ok(false);
        };

        let candidate = &self.pending[i];
        let branch = candidate.branch();

        // Create temp directory if needed
        std::fs::create_dir_all(&self.temp_dir)?;

        // Prefix with the candidate index because sanitize_for_filename's
        // short hash can collide for distinct branch names. Multiple cycles
        // keep their temporary worktrees alive until finalization.
        let safe_branch = worktrunk::path::sanitize_for_filename(branch);
        let temp_path = self.temp_dir.join(format!("{i}-{safe_branch}"));

        let msg = cformat!("Moving <bold>{branch}</> to temporary location...");
        eprintln!("{}", progress_message(msg));

        let src = candidate.wt.path.to_string_lossy();
        let dest = temp_path.to_string_lossy();
        self.repo
            .worktree_at(self.repo.repo_path()?)
            .run_command(&["worktree", "move", &src, &dest])
            .context("Failed to move worktree to temp")?;

        // Update current_locations to reflect the move
        let old_canonical = candidate
            .wt
            .path
            .canonicalize()
            .unwrap_or_else(|_| candidate.wt.path.clone());
        self.current_locations.remove(&old_canonical);
        self.positions[i] = Some(temp_path.clone());

        self.temp_relocated.push(TempRelocation {
            index: i,
            temp_path,
            original_path: candidate.wt.path.clone(),
        });
        self.moved.insert(i);

        Ok(true)
    }

    /// Move worktrees from temp locations to their final destinations.
    fn finalize_temp_relocations(
        &mut self,
        shell: Option<ShellPosition<'_>>,
    ) -> anyhow::Result<()> {
        for temp in std::mem::take(&mut self.temp_relocated) {
            let candidate = &self.pending[temp.index];
            let branch = candidate.branch();

            let src_display = format_path_for_display(&temp.original_path);
            let dest_display = format_path_for_display(&candidate.expected_path);

            // A worktree that moved after this one went to temp can now
            // enclose its target. Moving in would hide it inside that
            // worktree, so leave it registered where it is.
            if !matches!(self.containment(temp.index), Containment::Clear) {
                let temp_display = format_path_for_display(&temp.temp_path);
                bail!(
                    "{}",
                    cformat!(
                        "Cannot move <bold>{branch}</> to {dest_display} — another worktree now encloses that path; it remains @ {temp_display}"
                    )
                );
            }
            // A worktree that couldn't move can still sit at the target, or a
            // later move can have created it as a parent directory. `git
            // worktree move` would then move this one inside that directory,
            // so leave it registered where it is.
            if candidate.expected_path.exists() {
                let temp_display = format_path_for_display(&temp.temp_path);
                bail!(
                    "{}",
                    cformat!(
                        "Cannot move <bold>{branch}</> to {dest_display} — that path already exists; it remains @ {temp_display}"
                    )
                );
            }
            create_parent_dir(&candidate.expected_path)?;

            let src = temp.temp_path.to_string_lossy();
            let dest = candidate.expected_path.to_string_lossy();
            self.repo
                .worktree_at(self.repo.repo_path()?)
                .run_command(&["worktree", "move", &src, &dest])
                .context("Failed to move worktree from temp to final location")?;

            let msg = cformat!("Relocated <bold>{branch}</>: {src_display} → {dest_display}");
            eprintln!("{}", success_message(msg));

            self.positions[temp.index] = Some(candidate.expected_path.clone());
            self.relocated_entries.push(RelocatedEntry {
                branch: branch.to_string(),
                from: temp.original_path.clone(),
                to: candidate.expected_path.clone(),
            });
            follow_shell(
                shell,
                temp.index,
                &temp.original_path,
                &candidate.expected_path,
            )?;
        }

        Ok(())
    }
}

/// Create `dest`'s parent directory: `git worktree move` doesn't create leading
/// directories, unlike the `git worktree add` behind `wt switch --create`.
/// Callers first rule out a destination inside another worktree.
fn create_parent_dir(dest: &Path) -> anyhow::Result<()> {
    dest.parent()
        .map(std::fs::create_dir_all)
        .transpose()
        .with_context(|| {
            format!(
                "Failed to create the parent of {}",
                format_path_for_display(dest)
            )
        })?;
    Ok(())
}

/// Whether `path` strictly encloses `dest`, both canonicalized as far as they
/// exist.
fn encloses(path: &Path, dest: &Path) -> bool {
    let path = canonicalize_with_parents(path);
    dest != path && dest.starts_with(&path)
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
pub fn show_dry_run_preview(candidates: &[RelocationCandidate]) {
    // Dry-run preview is the command's answer (the relocations that would
    // happen), so it goes to stdout — see /writing-user-outputs.
    println!(
        "{}",
        info_message(format!(
            "{} worktree{} would be relocated:",
            candidates.len(),
            if candidates.len() == 1 { "" } else { "s" }
        ))
    );

    let preview_lines: Vec<String> = candidates
        .iter()
        .map(|c| {
            let branch = c.branch();
            let src_display = format_path_for_display(&c.wt.path);
            let dest_display = format_path_for_display(&c.expected_path);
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

/// Show message when all candidates were skipped during validation.
///
/// Only called when validation skipped every candidate, and at least one
/// candidate exists by then, so `skipped >= 1` always.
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
