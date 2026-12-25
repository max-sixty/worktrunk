//! Post-merge "finish" sequence: capture identity, decide on removal, register
//! the post-merge hook.
//!
//! Extracted from `handle_merge` so the merge command's body stays focused on
//! the merge ref-update itself. Three steps run in strict order:
//!
//! 1. Capture the feature worktree's path + commit BEFORE removal — afterward
//!    the worktree directory is gone, but post-merge hooks still need to
//!    reference it via Active template overrides.
//! 2. Decide whether to remove the feature worktree. Unless a condition
//!    preserves it, `ensure_clean` gates removal and `handle_remove_output`
//!    performs it (sharing the staging path with `wt remove`).
//! 3. Register the post-merge hook with the announcer. The caller owns
//!    `flush()` because it's a command-level lifecycle operation, not part of
//!    the finish sequence.
//!
//! The capture-before-removal ordering is enforced inside this function:
//! `feature_commit` is read from HEAD before the removal branch
//! runs, so post-merge hooks see the right SHA even after the worktree is
//! gone.

use std::path::Path;

use color_print::cformat;
use worktrunk::HookType;
use worktrunk::config::UserConfig;
use worktrunk::git::{BranchDeletionMode, Repository};
use worktrunk::path::format_path_for_display;
use worktrunk::styling::{eprintln, info_message};

use super::types::{RemovalPlan, SharedBranchCheckout};
use crate::commands::command_executor::{CommandContext, ForegroundStdin};
use crate::commands::context::CommandEnv;
use crate::commands::hook_plan::{ApprovedHookPlan, register_planned};
use crate::commands::hooks::HookAnnouncer;
use crate::commands::repository_ext::{
    compute_integration_reason, is_primary_worktree, live_sibling_checkout,
};
use crate::commands::template_vars::TemplateVars;
use crate::output::{
    BackgroundFallbackMode, CommandFailure, CommandResult, RemovalExecution, handle_remove_output,
    post_hook_display_path, pre_hook_display_path,
};

/// Inputs to [`finish_after_merge`]. Owned by the caller; this struct just
/// bundles them so the function signature stays readable.
pub struct FinishAfterMergeArgs<'a> {
    pub source_is_current: bool,
    pub current_branch: &'a str,
    pub target_branch: &'a str,
    pub target_worktree_path: Option<&'a Path>,
    pub remove: bool,
    pub verify: bool,
    pub yes: bool,
    /// The frozen, approved hook plan. `post-merge` and the removal's
    /// `pre-remove` / `post-remove` / `post-switch` execute only from this.
    pub plan: &'a ApprovedHookPlan,
}

/// Run the post-merge finish sequence: capture feature identity, optionally
/// remove the feature worktree, register the post-merge hook. Returns whether
/// the feature worktree was removed (the caller folds this into its
/// `--format=json` blob).
///
/// `announcer` is mutated in place; `flush()` stays with the caller because it
/// covers the whole command's background hooks (post-commit, post-remove,
/// post-switch, post-merge), not just this step.
/// Records the removal decision before fallible post-merge hook setup, so a
/// later error cannot discard a completed removal. `None` means cleanup did
/// not reach a confirmed outcome.
pub fn finish_after_merge(
    repo: &Repository,
    config: &UserConfig,
    env: &CommandEnv,
    announcer: &mut HookAnnouncer<'_>,
    args: FinishAfterMergeArgs<'_>,
) -> CommandResult<bool> {
    let FinishAfterMergeArgs {
        current_branch,
        source_is_current,
        target_branch,
        target_worktree_path,
        remove,
        verify,
        yes,
        plan,
    } = args;

    let on_target = current_branch == target_branch;

    // Destination: prefer the target branch's worktree; fall back to home path.
    let destination_path = match target_worktree_path {
        Some(path) => path.to_path_buf(),
        None => repo.home_path()?,
    };

    // Capture feature worktree identity BEFORE removal as Active overrides for
    // post-merge hooks. After removal the feature worktree is gone, but
    // post-merge hooks need to reference its branch, path, and commit. Skip the
    // subprocess when nothing reads the result (`--no-remove --no-hooks`).
    let mut feature_vars = TemplateVars::new().with_active_worktree(&env.worktree_path);
    let feature_commit = if verify || remove {
        repo.current_worktree().head_sha()?
    } else {
        None
    };
    if let Some(commit) = feature_commit.as_deref() {
        let short = repo
            .short_sha(commit)
            .unwrap_or_else(|_| commit.to_string());
        feature_vars = feature_vars.with_active_commit(commit, &short);
    }

    // Finish worktree unless removal is disabled or blocked.
    // `is_primary_worktree` is the same helper `wt remove` uses (Phase 2).
    let removed = if !remove {
        eprintln!("{}", info_message("Worktree preserved (--no-remove)"));
        false
    } else if on_target {
        eprintln!(
            "{}",
            info_message("Worktree preserved (already on target branch)")
        );
        false
    } else if is_primary_worktree(repo)? {
        eprintln!("{}", info_message("Worktree preserved (primary worktree)"));
        false
    } else if let Some(reason) = repo.current_worktree().lock_reason()? {
        // `git worktree lock` is "don't remove this", not "don't merge".
        // Merge already succeeded; skip cleanup the same way `--no-remove`
        // and primary-worktree do. `stage_worktree_removal` also refuses a
        // lock, so a path that skips this check still cannot trash the dir.
        let msg = match reason {
            Some(r) => format!("Worktree preserved (locked: {r})"),
            None => "Worktree preserved (locked)".to_string(),
        };
        eprintln!("{}", info_message(msg));
        false
    } else if repo.default_branch().as_deref() == Some(current_branch) {
        // `wt remove` refuses the default branch without `-D`, and merge always
        // uses SafeDelete. The merge already landed, so preserve the worktree
        // like the guards above rather than failing after the fact.
        eprintln!("{}", info_message("Worktree preserved (default branch)"));
        false
    } else if let Some((nested, work)) =
        // Listed afresh: the merge's own hooks may have added one.
        Repository::at(repo.discovery_path())?.nested_work(&env.worktree_path)?
    {
        eprintln!(
            "{}",
            info_message(cformat!(
                "Worktree preserved (worktree inside it @ <bold>{}</> {})",
                format_path_for_display(&nested),
                work.description()
            ))
        );
        false
    } else if let Some(nested) = Repository::at(repo.discovery_path())?
        .worktree_at(&env.worktree_path)
        .untracked_nested_worktrees()?
        .into_iter()
        .next()
    {
        // `wt remove` needs `--force` for it, and the merge has landed.
        eprintln!(
            "{}",
            info_message(cformat!(
                "Worktree preserved (contains worktree @ <bold>{nested}</>)"
            ))
        );
        false
    } else {
        let current_wt = repo.current_worktree();
        current_wt.ensure_clean("remove worktree after merge", Some(current_branch), false)?;

        let worktree_root = current_wt.root()?;

        // Merge reaches the same ref deletion `wt remove` does, so it asks the
        // same question: is this branch checked out anywhere else? Merging is
        // the likeliest way to meet a `--force` duplicate — the branch is
        // integrated, so nothing else would stop the delete, and deleting it
        // strands the duplicate at a null OID.
        let branch_checked_out_at =
            live_sibling_checkout(repo.list_worktrees()?, current_branch, &worktree_root).map(
                |sibling| SharedBranchCheckout::new(&sibling.path, &BranchDeletionMode::SafeDelete),
            );

        // A retained branch has no deletion to justify, so the integration
        // check is skipped rather than computed and discarded — same shape as
        // `prepare_worktree_removal`'s Phase 5.
        let (deletion_mode, display_target, integration_reason, missing_default_branch) =
            if branch_checked_out_at.is_some() {
                (BranchDeletionMode::Keep, None, None, None)
            } else {
                let check = compute_integration_reason(
                    repo,
                    &repo.capture_refs()?,
                    Some(current_branch),
                    Some(target_branch),
                    BranchDeletionMode::SafeDelete,
                );
                (
                    BranchDeletionMode::SafeDelete,
                    check
                        .effective_target
                        .or_else(|| Some(target_branch.to_string())),
                    check.reason,
                    check.missing_default_branch,
                )
            };

        // No config snapshot: `pre-remove` / `post-remove` were selected and
        // frozen into `plan` at the gate (anchored at `feature_path`), so the
        // executor needs no config — it runs only the frozen `plan`.
        let remove_result = RemovalPlan::Worktree {
            main_path: destination_path.clone(),
            worktree_path: worktree_root,
            changed_directory: source_is_current,
            branch_name: Some(current_branch.to_string()),
            deletion_mode,
            target_branch: display_target,
            integration_reason,
            missing_default_branch,
            force_worktree: false,
            removed_commit: feature_commit.clone(),
            branch_checked_out_at,
        };
        // The fate is dropped: merge's own reporting (`removed` in the JSON
        // blob, the removal messages) doesn't itemize the branch, and the
        // handler has already narrated any retention.
        handle_remove_output(
            &remove_result,
            RemovalExecution::Background(BackgroundFallbackMode::Detached),
            ForegroundStdin::Inherit,
            plan,
            false,
            announcer,
        )
        .map_err(|failure| failure.map_result(|_| true))?;
        true
    };

    let finish = (|| -> anyhow::Result<()> {
        if verify {
            // Post-merge hooks run in the destination worktree (target). `ctx.repo`
            // is rooted there only for template *rendering* (the feature worktree
            // may be gone); the command set is the frozen `plan`, anchored at
            // `destination_path` at the gate — no re-read of the destination's
            // (now post-merge) `.config/wt.toml`.
            let dest_repo = Repository::at(&destination_path)?;
            let ctx = CommandContext::new(
                &dest_repo,
                config,
                Some(current_branch),
                &destination_path,
                yes,
            );
            let display_path = if removed && source_is_current {
                post_hook_display_path(&destination_path)
            } else {
                pre_hook_display_path(&destination_path)
            };

            let mut vars = feature_vars.with_target(target_branch);
            if let Some(p) = target_worktree_path {
                vars = vars.with_target_worktree_path(p);
            }
            register_planned(
                announcer,
                plan,
                &destination_path,
                &ctx,
                HookType::PostMerge,
                &vars.as_extra_vars(),
                display_path,
            )?;
        }

        Ok(())
    })();
    finish
        .map(|()| removed)
        .map_err(|error| CommandFailure::with_result(error, removed))
}
