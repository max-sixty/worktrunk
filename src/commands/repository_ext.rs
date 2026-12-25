use std::path::{Path, PathBuf};

use super::worktree::{RemovalPlan, SharedBranchCheckout};
use anyhow::{Context, bail};
use color_print::cformat;
use worktrunk::config::StageMode;
use worktrunk::git::{
    BranchDeletionMode, GitError, IntegrationReason, RefSnapshot, Repository, WorkingTree,
    WorktreeInfo, parse_porcelain_z, parse_untracked_files,
};
use worktrunk::path::format_path_for_display;
use worktrunk::styling::{eprintln, format_with_gutter, hint_message, warning_message};

/// Target for worktree removal.
#[derive(Debug)]
pub enum RemoveTarget {
    /// Delete a branch that has no worktree.
    ///
    /// A branch names a worktree only while it has exactly one: let it name
    /// two, which `git worktree add --force` allows, and the lookup silently
    /// picks git's first-listed checkout. So callers resolve first and pass
    /// [`WorktreePath`](Self::WorktreePath) for anything that has a worktree,
    /// and this variant carries only the branch-only case. One that has since
    /// acquired a worktree lost the race and errors rather than removing it
    /// unasked.
    BranchOnly(String),
    /// Remove the exact worktree at this path (supports detached HEAD and
    /// duplicate branch checkouts).
    WorktreePath(PathBuf),
}

/// CLI-only helpers implemented on [`Repository`] via an extension trait so we can keep orphan
/// implementations inside the binary crate.
pub trait RepositoryCliExt {
    /// Prepare the removal of whichever worktree or branch [`RemoveTarget`]
    /// names.
    ///
    /// Returns a `RemovalPlan` describing what will be removed. The actual
    /// removal is performed by the output handler. Planning is a pure read —
    /// every mutation, including unregistering a stale worktree entry
    /// (`RemovalPlan::BranchOnly::prune_entry`), happens at execution — so
    /// callers may plan speculatively: on a `--dry-run` scan, before an
    /// approval prompt, or on the picker's event loop.
    ///
    /// `current_path` is the worktree the caller started in. Callers resolve it
    /// once at their boundary so target preparation never depends on a later
    /// process-CWD lookup (notably on picker and prune background paths).
    ///
    /// `worktrees` provides a pre-fetched worktree list to avoid redundant
    /// `git worktree list` calls. Pass `None` to fetch on demand.
    ///
    /// `snapshot` provides a pre-captured ref snapshot to avoid redundant
    /// `for-each-ref` scans when preparing many removals in a row (e.g.
    /// `step_prune` validates one candidate per loop iteration). Pass `None`
    /// to capture a fresh snapshot inside this call.
    #[allow(clippy::too_many_arguments)]
    fn prepare_worktree_removal(
        &self,
        target: RemoveTarget,
        deletion_mode: BranchDeletionMode,
        force_worktree: bool,
        current_path: &Path,
        worktrees: Option<&[WorktreeInfo]>,
        snapshot: Option<&RefSnapshot>,
    ) -> anyhow::Result<RemovalPlan>;

    /// Refuse the push when target-worktree changes overlap the push range.
    ///
    /// Uncommitted changes at paths the push range doesn't touch are left
    /// alone — the two-tree merge in `advance_target` carries them in place —
    /// so this only names the files that genuinely conflict, before anything
    /// moves.
    ///
    /// The push range is `target_tip..source`, where `source` is a commit or the
    /// tree one is expected to have; `target_branch` only names the branch in
    /// the error.
    ///
    /// The caller has already established that `target_worktree` exists on disk
    /// (`MergeContext::prepare` refuses a registered-but-missing worktree), so
    /// the status read here is free to fail if the directory is gone.
    ///
    /// Ignored files are deliberately out of scope — they're absent from the
    /// `git status --porcelain` read this works from, and matching git there is
    /// the decision, not an oversight. The module spec in
    /// `commands/worktree/push.rs` says why.
    fn ensure_no_target_conflicts(
        &self,
        target_worktree: Option<&PathBuf>,
        target_branch: &str,
        target_tip: &str,
        source: &str,
    ) -> anyhow::Result<()>;

    /// Check if HEAD is a linear extension of the target branch.
    ///
    /// Returns true when:
    /// 1. The merge-base equals target's SHA (target hasn't advanced), AND
    /// 2. There are no merge commits between target and HEAD (history is linear)
    ///
    /// This detects branches that have merged the target into themselves — such
    /// branches need rebasing to linearize history even though merge-base equals target.
    fn is_rebased_onto(&self, target: &str) -> anyhow::Result<bool>;
}

impl RepositoryCliExt for Repository {
    #[allow(clippy::too_many_arguments)]
    fn prepare_worktree_removal(
        &self,
        target: RemoveTarget,
        deletion_mode: BranchDeletionMode,
        force_worktree: bool,
        current_path: &Path,
        worktrees: Option<&[WorktreeInfo]>,
        snapshot: Option<&RefSnapshot>,
    ) -> anyhow::Result<RemovalPlan> {
        let worktrees = match worktrees {
            Some(wts) => wts,
            None => self.list_worktrees()?,
        };
        // Primary worktree path, or the repo base for a bare repo with no
        // worktree on the default branch.
        let primary_path = self.home_path()?;

        // Reuse caller's snapshot when present; otherwise capture once for
        // branch-only integration checks below.
        let owned_snapshot;
        let snapshot = match snapshot {
            Some(s) => s,
            None => {
                owned_snapshot = self.capture_refs()?;
                &owned_snapshot
            }
        };

        // Phase 1: Resolve target to branch name and worktree disposition.
        // BranchOnly variants don't early-return — they go through shared validation below.
        enum Resolved {
            Worktree {
                path: PathBuf,
                branch: Option<String>,
                is_current: bool,
            },
            BranchOnly {
                /// Path of the stale worktree entry this fell back from,
                /// carried into the plan for execution-time pruning. `None`
                /// when the branch has no worktree entry at all, which is also
                /// the only case with no sibling to check — a branch that has
                /// one resolves to `Worktree` above, or, named as a
                /// [`RemoveTarget::BranchOnly`] target, errors.
                pruned_from: Option<PathBuf>,
                branch: String,
            },
        }

        let resolved = match target {
            RemoveTarget::BranchOnly(branch) => {
                // The caller established there was no worktree, so one here
                // appeared in between. Falling through would remove it — the
                // wrong operation, and on a worktree nobody named — so the
                // race surfaces instead. `wt remove <path>` is the spelling
                // that does mean "remove that worktree".
                if let Some(wt) = worktrees
                    .iter()
                    .find(|wt| wt.branch.as_deref() == Some(branch.as_str()))
                {
                    // `path` is already shell-ready, so the suggested command
                    // interpolates it rather than passing it through
                    // `suggest_command`, which would escape it a second time.
                    let path = format_path_for_display(&wt.path);
                    bail!(cformat!(
                        "Branch <bold>{branch}</> gained a worktree @ <bold>{path}</> since it was selected; to remove that worktree, run <bold>wt remove {path}</>"
                    ));
                }
                // Check the branch exists locally, so a typo or a remote-only
                // name reports itself rather than deleting nothing.
                let branch_handle = self.branch(&branch);
                if !branch_handle.exists_locally()? {
                    let remotes = branch_handle.remotes()?;
                    if !remotes.is_empty() {
                        return Err(GitError::RemoteOnlyBranch {
                            branch,
                            remote: remotes[0].clone(),
                        }
                        .into());
                    }
                    return Err(GitError::BranchNotFound {
                        branch,
                        show_create_hint: false,
                        last_fetch_ago: None,
                        pr_mr_platform: None,
                    }
                    .into());
                }
                Resolved::BranchOnly {
                    pruned_from: None,
                    branch,
                }
            }
            RemoveTarget::WorktreePath(lookup_path) => {
                let wt = worktrees
                    .iter()
                    .find(|wt| worktrunk::path::paths_match(&wt.path, &lookup_path))
                    .ok_or_else(|| {
                        anyhow::anyhow!("Worktree not found at {}", lookup_path.display())
                    })?;
                // Lock guard first, before the missing-directory fallback. A
                // lock means "don't remove this", and a temporarily-absent
                // directory (removable media, a network mount, a dropped VPN)
                // is exactly the case `git worktree lock` exists for — so an
                // absent directory must not route a locked worktree into the
                // pruning + branch-deletion path below (#3645). `--force` does
                // not override the lock, matching `git worktree remove`.
                if wt.locked.is_some() {
                    let name = wt
                        .branch
                        .clone()
                        .unwrap_or_else(|| wt.dir_name().to_string());
                    return Err(GitError::WorktreeLocked {
                        branch: name,
                        path: wt.path.clone(),
                        reason: wt.locked.clone(),
                    }
                    .into());
                }
                // Stale entry — git calls it prunable once `<path>/.git` is
                // gone, whether the whole directory went (an external `rm -rf`)
                // or was recreated empty (an interrupted `wt switch`). Git
                // withholds `prunable` from a locked entry, and the lock guard
                // above has returned for those anyway. Fall back to branch-only
                // deletion, recording the entry in the plan so execution
                // unregisters it and leaves any directory in place — planning
                // stays a pure read (`wt step prune`'s scan doubles as
                // `--dry-run`, and `wt remove` plans before its approval
                // prompt). The recorded prune names this worktree rather than
                // sweeping the repo, so a sibling whose directory is merely
                // absent right now keeps its registration. An entry whose
                // registration holds staged changes or an operation partway
                // through is kept unless `--force` waives it, as it waives a
                // live worktree's uncommitted changes: unregistering deletes
                // those, and `git worktree repair` can still bring them back.
                if wt.is_prunable() {
                    // A detached entry has no branch to fall back to, and no
                    // plan shape of its own, so it is reported rather than
                    // removed. `wt step prune` unregisters one without a plan.
                    let Some(branch) = wt.branch.clone() else {
                        return Err(GitError::worktree_missing(
                            wt.dir_name().to_string(),
                            &wt.path,
                        )
                        .into());
                    };
                    if !force_worktree && let Some(work) = self.stale_worktree_work(&wt.path)? {
                        return Err(GitError::StaleWorktreeHoldsWork {
                            branch,
                            path: wt.path.clone(),
                            directory_remains: wt.path.is_dir(),
                            work,
                        }
                        .into());
                    }
                    Resolved::BranchOnly {
                        pruned_from: Some(wt.path.clone()),
                        branch,
                    }
                } else {
                    let is_current = worktrunk::path::paths_match(&wt.path, current_path);
                    Resolved::Worktree {
                        path: wt.path.clone(),
                        branch: wt.branch.clone(),
                        is_current,
                    }
                }
            }
        };

        // Phase 2: Main-worktree guard (before default-branch check, since
        // -D can't override the main worktree restriction).
        if let Resolved::Worktree { ref path, .. } = resolved
            && !self.worktree_at(path).is_linked()?
        {
            return Err(GitError::CannotRemoveMainWorktree.into());
        }

        // Phase 3: Branch-level validation (applies to ALL paths).
        let branch_name = match &resolved {
            Resolved::Worktree { branch, .. } => branch.as_deref(),
            Resolved::BranchOnly { branch, .. } => Some(branch.as_str()),
        };
        if let Some(branch) = branch_name {
            check_not_default_branch(self, branch, &deletion_mode)?;
        }
        // An orphan worktree's branch is unborn until its first commit: it has
        // no ref, so there is nothing for the removal to delete.
        let branch_unborn =
            branch_name.is_some_and(|branch| snapshot.local_branch(branch).is_none());

        // Phase 4: Return BranchOnly early (after validation), or continue to
        // worktree-level checks. Branch-only removals have no pre-remove hook,
        // so their integration decision can be computed here.
        let (worktree_path, branch_name, is_current) = match resolved {
            Resolved::BranchOnly {
                pruned_from,
                branch,
            } => {
                // The missing-directory fallback reaches the same ref deletion a
                // worktree removal does, so it needs the same guard: a sibling
                // checkout whose directory is intact would be orphaned by it.
                let shared = pruned_from.as_deref().and_then(|target| {
                    live_sibling_checkout(worktrees, &branch, target)
                        .map(|sibling| SharedBranchCheckout::new(&sibling.path, &deletion_mode))
                });
                // A shared branch stays for its sibling, and an unborn one has
                // no ref to delete, so either way pruning the entry is the whole
                // removal.
                if shared.is_some() || branch_unborn {
                    return Ok(RemovalPlan::BranchOnly {
                        branch_name: branch,
                        deletion_mode: BranchDeletionMode::Keep,
                        prune_entry: pruned_from,
                        target_branch: None,
                        integration_reason: None,
                        branch_checked_out_at: shared,
                        detached_worktree: None,
                    });
                }
                let default_branch = self.default_branch();
                let target = default_branch.as_deref().or(Some("HEAD"));
                let check = compute_integration_reason(
                    self,
                    snapshot,
                    Some(&branch),
                    target,
                    deletion_mode,
                );
                // With no verdict, the deletion step would report the branch as
                // unmerged; a cached default branch that no longer exists is the
                // real reason, and it has a fix the user can run.
                if let Some(err) = check.missing_default_branch {
                    return Err(err.into());
                }
                return Ok(RemovalPlan::BranchOnly {
                    branch_name: branch,
                    deletion_mode,
                    prune_entry: pruned_from,
                    target_branch: check.effective_target,
                    integration_reason: check.reason,
                    branch_checked_out_at: None,
                    detached_worktree: None,
                });
            }
            Resolved::Worktree {
                path,
                branch,
                is_current,
            } => (path, branch, is_current),
        };

        // Phase 5: Remaining worktree-level validation.
        let target_wt = self.worktree_at(&worktree_path);

        // Ownership first: `ensure_clean` below runs `git status` in the
        // directory, so against a foreign occupant it reports that
        // repository's dirt as this worktree's and points at `--force`, the
        // one flag that would carry the removal through. Planning is also
        // upstream of the "Removing …" announcement, so the refusal arrives
        // before wt claims to be doing it.
        //
        // `stage_worktree_removal` asks again at the rename, and that is a
        // genuine re-check rather than a repeat of this one: the gate reads the
        // directory's `.git` entry every call, so a directory swapped in
        // between — across the approval prompt and the `pre-remove` hook — is
        // caught there.
        target_wt.ensure_holds_this_worktree()?;

        // Before `ensure_clean`, which reports an untracked nested worktree as
        // this one's change and points at `--force`.
        self.ensure_nested_work_kept(&worktree_path, branch_name.as_deref())?;

        if force_worktree {
            target_wt.ensure_nested_clones_kept(branch_name.as_deref())?;
        } else {
            target_wt.ensure_own_work_kept(branch_name.as_deref())?;
        }

        // main_path: where post-remove hooks run from and background removal
        // executes. Prefer the primary worktree for stability (the removed worktree
        // is gone, and cwd may itself be a removal candidate during prune).
        // Fall back to cwd when the primary worktree IS the one being removed
        // (bare repo only — normal repos guard this in Phase 2 above).
        // changed_directory: whether the user needs to cd away from cwd.
        let changed_directory = is_current;
        let main_path = if worktree_path == primary_path {
            current_path.to_path_buf()
        } else {
            primary_path
        };

        let branch_checked_out_at = branch_name.as_deref().and_then(|branch| {
            live_sibling_checkout(worktrees, branch, &worktree_path)
                .map(|sibling| SharedBranchCheckout::new(&sibling.path, &deletion_mode))
        });

        // Resolve target branch and integration verdict for display and
        // retention prediction. The actual branch deletion re-decides against
        // fresh refs (`delete_branch_if_safe`'s CAS), so this is display-only.
        //
        // A shared branch, retained for its sibling, skips all of it, as does
        // an unborn one, which has nothing to delete. Forcing `Keep` — the
        // single chokepoint every deletion path honors — settles the outcome,
        // so an integration verdict would only be computed to be ignored, and
        // beside a branch that survives it reads as a contradiction.
        let (deletion_mode, target_branch, integration_reason, missing_default_branch) =
            if branch_checked_out_at.is_some() || branch_unborn {
                (BranchDeletionMode::Keep, None, None, None)
            } else {
                let default_branch = self.default_branch();
                let target_branch = match (&default_branch, &branch_name) {
                    (Some(db), Some(bn)) if db == bn => None,
                    _ => default_branch,
                };
                let check = compute_integration_reason(
                    self,
                    snapshot,
                    branch_name.as_deref(),
                    target_branch.as_deref(),
                    deletion_mode,
                );
                (
                    deletion_mode,
                    check.effective_target.or(target_branch),
                    check.reason,
                    check.missing_default_branch,
                )
            };

        // Capture commit SHA before removal for post-remove hook template variables.
        // This ensures {{ commit }} references the removed worktree's state.
        let removed_commit = target_wt.head_sha()?;

        // No `.config/wt.toml` snapshot: `pre-remove` / `post-remove` were
        // selected and frozen into the `ApprovedHookPlan` at the gate
        // (`remove.rs`'s `approve_remove`), anchored at this worktree's path,
        // so the executor needs no config — it runs only the frozen plan.
        Ok(RemovalPlan::Worktree {
            main_path,
            worktree_path,
            changed_directory,
            branch_name,
            deletion_mode,
            target_branch,
            integration_reason,
            missing_default_branch,
            force_worktree,
            removed_commit,
            branch_checked_out_at,
        })
    }

    fn ensure_no_target_conflicts(
        &self,
        target_worktree: Option<&PathBuf>,
        target_branch: &str,
        target_tip: &str,
        source: &str,
    ) -> anyhow::Result<()> {
        let Some(wt_path) = target_worktree else {
            return Ok(());
        };

        // `-uall` lists individual files inside untracked directories — the
        // default collapses them to a single `dir/` entry, which can never
        // match a file path in the push range — and, being explicit, it
        // overrides a user's `status.showUntrackedFiles=no`. `-z` handles
        // filenames with spaces and renames ("XY path\0" for normal files,
        // "XY new_path\0old_path\0" for renames/copies).
        let wt = self.worktree_at(wt_path);
        let wt_status_output = wt.run_command_bytes(&["status", "--porcelain", "-z", "-uall"])?;
        if wt_status_output.is_empty() {
            return Ok(());
        }

        let push_files = self.changed_files(target_tip, source)?;
        let wt_files = parse_porcelain_z(&wt_status_output);

        let overlapping: Vec<String> = push_files
            .iter()
            .filter(|f| wt_files.contains(f))
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect();

        if !overlapping.is_empty() {
            return Err(GitError::ConflictingChanges {
                target_branch: target_branch.to_string(),
                files: overlapping,
                worktree_path: wt_path.clone(),
            }
            .into());
        }

        Ok(())
    }

    fn is_rebased_onto(&self, target: &str) -> anyhow::Result<bool> {
        let head = self
            .current_worktree()
            .run_command(&["rev-parse", "HEAD"])?;
        let head = head.trim();
        // Orphan branches have no common ancestor, so they can't be "rebased onto" target
        let Some(merge_base) = self.merge_base(head, target)? else {
            return Ok(false);
        };
        // `merge_base` peels an annotated tag to the commit it points at; a bare
        // `rev-parse` returns the tag object's own SHA. Comparing the two forms
        // never matches, so an annotated-tag target would always be reported as
        // needing a rebase — and `wt step rebase <annotated-tag>` would replay
        // nothing while announcing "Rebased onto <tag>". Peel both sides.
        let target_sha = self
            .run_command(&[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{target}^{{commit}}"),
            ])?
            .trim()
            .to_string();

        if merge_base != target_sha {
            return Ok(false); // Target has advanced past merge-base
        }

        // Check for merge commits — if present, history is not linear
        let merge_commits = self
            .run_command(&[
                "rev-list",
                "--merges",
                "--end-of-options",
                &format!("{target}..{head}"),
            ])?
            .trim()
            .to_string();

        Ok(merge_commits.is_empty())
    }
}

/// Check if the current worktree is the primary worktree (should not be removed).
///
/// Returns true for the main worktree in normal repos and the default branch
/// worktree in bare repos. Used by `wt merge` to skip removal silently, and
/// by `prepare_worktree_removal` Phase 2 (which errors instead of skipping).
pub(crate) fn is_primary_worktree(repo: &Repository) -> anyhow::Result<bool> {
    let current_root = repo.current_worktree().root()?;
    let primary = repo.primary_worktree()?;
    Ok(primary.as_deref() == Some(current_root.as_path()))
}

/// The planning-time integration check behind a branch deletion.
pub(crate) struct IntegrationCheck {
    /// Why the branch counts as integrated; `None` when it doesn't, or when
    /// the check didn't run or failed.
    pub reason: Option<IntegrationReason>,
    /// The target the verdict was reached against, which may differ from the
    /// local default branch (e.g., `origin/main` when upstream is ahead).
    pub effective_target: Option<String>,
    /// The target is the cached default branch and its ref is missing
    /// ([`GitError::StaleDefaultBranch`] or [`GitError::UnbornDefaultBranch`]).
    /// Only recorded when a deletion would run: the safe deletion fails with
    /// this same error, so the missing verdict doesn't mean "unmerged".
    pub missing_default_branch: Option<GitError>,
}

/// Compute integration reason and effective target for branch deletion.
///
/// Returns an empty check if:
/// - `deletion_mode` is `ForceDelete` (skip integration check)
/// - `branch_name` is `None` (detached HEAD)
/// - `target_branch` is `None` (no target to check against)
///
/// Errors from the check collapse to no verdict, except a missing cached
/// default branch, which is kept in
/// [`missing_default_branch`](IntegrationCheck::missing_default_branch).
///
/// Note: Integration is computed even for `Keep` mode so we can inform the user
/// if the flag had an effect (branch was integrated) or not (branch was unmerged).
pub(crate) fn compute_integration_reason(
    repo: &Repository,
    snapshot: &RefSnapshot,
    branch_name: Option<&str>,
    target_branch: Option<&str>,
    deletion_mode: BranchDeletionMode,
) -> IntegrationCheck {
    let mut check = IntegrationCheck {
        reason: None,
        effective_target: None,
        missing_default_branch: None,
    };
    // Skip for force delete (we'll delete regardless of integration status)
    // But compute for keep mode so we can inform user if the flag had no effect
    if deletion_mode.is_force() {
        return check;
    }
    let Some((branch, target)) = branch_name.zip(target_branch) else {
        return check;
    };
    match repo.integration_reason(snapshot, branch, target) {
        Ok((effective_target, reason)) => {
            check.reason = reason;
            check.effective_target = Some(effective_target);
        }
        Err(err) => {
            if !deletion_mode.should_keep()
                && let Ok(
                    err @ (GitError::StaleDefaultBranch { .. }
                    | GitError::UnbornDefaultBranch { .. }),
                ) = err.downcast::<GitError>()
            {
                check.missing_default_branch = Some(err);
            }
        }
    }
    check
}

/// The worktree, other than the one being removed, whose checkout of `branch`
/// deleting the ref would orphan.
///
/// A branch reaches two worktrees only through `git worktree add --force`,
/// which worktrunk never runs itself. Once it has, the ref is live in both, and
/// worktrunk deletes branches with `git update-ref` — git's compare-and-swap
/// primitive, which unlike `git branch -d` does not refuse a ref that is
/// checked out somewhere. Deleting it leaves the other checkout at a null OID
/// with an unresolvable `HEAD`, so every removal that could delete a branch
/// asks this first.
///
/// Only a live directory counts: a sibling entry whose directory is gone is
/// stale metadata awaiting `git worktree prune`, not a checkout with anything
/// to lose, and retaining a branch for it would strand the branch and point the
/// user at a directory that isn't there.
///
/// `exists()` is the test, not [`Repository::worktree_is_unusable`], which the
/// rest of the removal path uses. The two disagree on a directory that is
/// present but no longer holds its worktree, and the disagreement is
/// asymmetric: calling a dead sibling live retains a branch nobody needed,
/// while calling a live one dead deletes a branch a checkout still resolves.
/// This answer only ever gates a deletion, so it takes the conservative test.
pub(crate) fn live_sibling_checkout<'a>(
    worktrees: &'a [WorktreeInfo],
    branch: &str,
    removing: &Path,
) -> Option<&'a WorktreeInfo> {
    worktrees.iter().find(|wt| {
        wt.branch.as_deref() == Some(branch)
            && !worktrunk::path::paths_match(&wt.path, removing)
            && wt.path.exists()
    })
}

/// Reject removing the default branch unless force-delete is set.
///
/// The default branch is the integration target — checking it against itself is
/// tautological (same logic as `wt list`'s `is_main` guard in
/// `check_integration_state`).
pub(crate) fn check_not_default_branch(
    repo: &Repository,
    branch: &str,
    deletion_mode: &BranchDeletionMode,
) -> anyhow::Result<()> {
    if !deletion_mode.is_force() && repo.default_branch().as_deref() == Some(branch) {
        return Err(GitError::CannotRemoveDefaultBranch {
            branch: branch.to_string(),
        }
        .into());
    }
    Ok(())
}

/// Stage the paths `mode` selects for a commit, first warning about any
/// untracked paths that all-files mode is about to add.
///
/// Commit paths call this on both sides of the `pre-commit` hooks: before them
/// so a hook that reads the index (`pre-commit run`, lint-staged,
/// `git diff --cached`) sees the changes about to be committed, and, when a
/// hook ran, after them so a formatter hook's edits land in the commit. The
/// second call warns only about untracked paths the hooks created.
pub(crate) fn auto_stage(wt: &WorkingTree, mode: StageMode) -> anyhow::Result<()> {
    if mode == StageMode::All {
        warn_about_untracked_files(wt)?;
    }
    wt.stage(mode)
}

/// Warn about untracked files that will be auto-staged.
///
/// Paths come from git's `normal` untracked mode, which overrides a
/// `status.showUntrackedFiles=no` that would hide them and names a wholly
/// untracked directory once as `dir/`. A directory of generated files then
/// takes one row instead of pushing the paths beside it past the cap.
///
/// The listing has at most `MAX_ROWS` rows. Past that many paths, the last row
/// is a hint counting the rest, which is always at least two paths.
fn warn_about_untracked_files(wt: &WorkingTree) -> anyhow::Result<()> {
    const MAX_ROWS: usize = 10;

    let status = wt
        .status_without_nested_worktrees(&["status", "--porcelain", "-z", "-unormal"])
        .context("Failed to get status")?;
    let files = parse_untracked_files(&String::from_utf8_lossy(&status));
    if files.is_empty() {
        return Ok(());
    }

    let count = files.len();
    let path_word = if count == 1 { "path" } else { "paths" };
    eprintln!(
        "{}",
        warning_message(format!("Auto-staging {count} untracked {path_word}:"))
    );

    let listed = if count > MAX_ROWS {
        MAX_ROWS - 1
    } else {
        count
    };
    eprintln!("{}", format_with_gutter(&files[..listed].join("\n"), None));
    if listed < count {
        let omitted = count - listed;
        eprintln!("{}", hint_message(format!("… and {omitted} other paths")));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use worktrunk::git::{BranchDeletionOutcome, execute_branch_deletion};
    use worktrunk::testing::TestRepo;

    /// A branch-only plan is only a snapshot of topology. If another process
    /// checks the branch out before execution, the final safe-delete guard must
    /// retain the ref so the new worktree's HEAD stays resolvable.
    #[test]
    fn branch_only_execution_rechecks_worktree_topology() {
        let test = TestRepo::with_initial_commit();
        test.create_branch("feature");
        let repo = Repository::at(test.root_path()).unwrap();
        let current_path = test.root_path().to_path_buf();

        let plan = repo
            .prepare_worktree_removal(
                RemoveTarget::BranchOnly("feature".to_string()),
                BranchDeletionMode::SafeDelete,
                false,
                &current_path,
                None,
                None,
            )
            .unwrap();
        assert!(matches!(plan, RemovalPlan::BranchOnly { .. }));

        let checkout = test.home_path().join("repo.feature-raced-checkout");
        test.run_git(&["worktree", "add", checkout.to_str().unwrap(), "feature"]);

        let result = execute_branch_deletion(&repo, "feature", "main", false).unwrap();
        let BranchDeletionOutcome::RetainedCheckedOut { path } = result.outcome else {
            panic!("safe deletion must report the checkout added after planning");
        };
        assert!(
            worktrunk::path::paths_match(&path, &checkout),
            "retention should name the checkout: {} != {}",
            path.display(),
            checkout.display()
        );
        assert!(
            repo.run_command(&["rev-parse", "--verify", "refs/heads/feature"])
                .is_ok(),
            "the checked-out branch ref must survive"
        );
        assert!(
            repo.worktree_at(&checkout)
                .run_command(&["rev-parse", "--verify", "HEAD"])
                .is_ok(),
            "the new checkout must not be orphaned"
        );
    }

    /// Duplicate checkout detection excludes the worktree being removed by
    /// canonical path identity, not by its literal spelling, and still finds a
    /// separate checkout of the same branch.
    #[test]
    fn duplicate_checkout_detection_compares_paths_canonically() {
        let mut test = TestRepo::with_initial_commit();
        let removed = test.add_worktree("feature");
        let survivor = test.home_path().join("repo.feature-survivor");
        test.run_git(&[
            "worktree",
            "add",
            "--force",
            survivor.to_str().unwrap(),
            "feature",
        ]);

        let alias_anchor = removed.join("alias-anchor");
        std::fs::create_dir(&alias_anchor).unwrap();
        let removed_alias = alias_anchor.join("..");
        let repo = Repository::at(test.root_path()).unwrap();
        let worktrees = repo.list_worktrees().unwrap();

        let found = live_sibling_checkout(worktrees, "feature", &removed_alias).unwrap();
        assert!(
            worktrunk::path::paths_match(&found.path, &survivor),
            "only the canonical target path may be excluded"
        );
    }

    #[test]
    fn test_parse_untracked_files_single() {
        assert_eq!(parse_untracked_files("?? new.txt\0"), vec!["new.txt"]);
    }

    #[test]
    fn test_parse_untracked_files_multiple() {
        assert_eq!(
            parse_untracked_files("?? file1.txt\0?? file2.txt\0?? file3.txt\0"),
            vec!["file1.txt", "file2.txt", "file3.txt"]
        );
    }

    #[test]
    fn test_parse_untracked_files_ignores_modified() {
        // Only untracked files should be collected
        assert_eq!(
            parse_untracked_files(" M modified.txt\0?? untracked.txt\0"),
            vec!["untracked.txt"]
        );
    }

    #[test]
    fn test_parse_untracked_files_ignores_staged() {
        assert_eq!(
            parse_untracked_files("M  staged.txt\0?? untracked.txt\0"),
            vec!["untracked.txt"]
        );
    }

    #[test]
    fn test_parse_untracked_files_empty() {
        assert!(parse_untracked_files("").is_empty());
    }

    #[test]
    fn test_parse_untracked_files_skips_rename_old_path() {
        // Rename entries have old path as second NUL-separated field
        // Should only have untracked file, not the rename paths
        assert_eq!(
            parse_untracked_files("R  new.txt\0old.txt\0?? untracked.txt\0"),
            vec!["untracked.txt"]
        );
    }

    #[test]
    fn test_parse_untracked_files_with_spaces() {
        assert_eq!(
            parse_untracked_files("?? file with spaces.txt\0"),
            vec!["file with spaces.txt"]
        );
    }

    #[test]
    fn test_parse_untracked_files_no_untracked() {
        // All files are tracked (modified, staged, etc.)
        assert!(parse_untracked_files(" M file1.txt\0M  file2.txt\0").is_empty());
    }
}
