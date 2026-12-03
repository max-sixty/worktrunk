//! Merge resolves its source once, then carries that context through every
//! mutation and hook. The invoking worktree is tracked separately: removing
//! another source must not emit a shell directory change or a post-switch hook.

use std::path::Path;

use anyhow::Context;
use color_print::cformat;
use worktrunk::HookType;
use worktrunk::config::{MergeConfig, ProjectId, UserConfig};
use worktrunk::git::Repository;
use worktrunk::path::format_path_for_display;
use worktrunk::styling::{eprintln, info_message};

use crate::output::print_json;

use super::command_approval::approve_commit_template_append;
use super::command_executor::FailureStrategy;
use super::commit::{CommitOptions, HookGate, PreApprovedGuidance};
use super::context::CommandEnv;
use super::flag_pair;
use super::hook_plan::{ApprovedHookPlan, HookPlanBuilder, execute_planned_hook};
use super::hooks::HookAnnouncer;
use super::template_vars::TemplateVars;
use super::worktree::{
    FinishAfterMergeArgs, MergeOperations, PushKind, finish_after_merge, handle_no_ff_merge,
    handle_push,
};

/// Tri-state CLI overrides for the six `wt merge` boolean flags. `None` =
/// fall through to effective config; `Some(b)` = user explicitly chose.
pub struct MergeFlagOverrides {
    pub squash: Option<bool>,
    pub commit: Option<bool>,
    pub rebase: Option<bool>,
    pub remove: Option<bool>,
    pub ff: Option<bool>,
    pub verify: Option<bool>,
}

impl MergeFlagOverrides {
    pub fn from_cli(args: &crate::cli::MergeArgs) -> Self {
        Self {
            squash: flag_pair(args.squash, args.no_squash),
            commit: flag_pair(args.commit, args.no_commit),
            rebase: flag_pair(args.rebase, args.no_rebase),
            remove: flag_pair(args.remove, args.no_remove),
            ff: flag_pair(args.ff, args.no_ff),
            verify: flag_pair(args.verify, args.no_hooks || args.no_verify),
        }
    }

    /// Apply the override → effective-config → default-true chain.
    pub fn resolve(&self, config: &MergeConfig) -> ResolvedMergeFlags {
        ResolvedMergeFlags {
            squash: self.squash.unwrap_or(config.squash()),
            commit: self.commit.unwrap_or(config.commit()),
            rebase: self.rebase.unwrap_or(config.rebase()),
            remove: self.remove.unwrap_or(config.remove()),
            ff: self.ff.unwrap_or(config.ff()),
            verify: self.verify.unwrap_or(config.verify()),
        }
    }
}

pub struct ResolvedMergeFlags {
    pub squash: bool,
    pub commit: bool,
    pub rebase: bool,
    pub remove: bool,
    pub ff: bool,
    pub verify: bool,
}

/// Options for the merge command. `flags` carries tri-state CLI overrides for
/// the six boolean flags; `stage` is the same shape but for stage mode.
pub struct MergeOptions<'a> {
    pub target: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub flags: MergeFlagOverrides,
    pub yes: bool,
    pub stage: Option<super::commit::StageMode>,
    pub format: crate::cli::SwitchFormat,
}

/// Build the frozen [`ApprovedHookPlan`] for the merge's covered hooks, gating
/// every project command once.
///
/// Every hook selects its commands from the source worktree's
/// `.config/wt.toml` — `repo`'s cwd, including when selected with `--branch`.
/// The *anchor* — the executor's plan lookup key — is the worktree each hook
/// runs in:
///
/// - `pre-commit` / `post-commit` / `pre-merge` / `pre-remove` / `post-remove`
///   → the feature worktree.
/// - `post-merge` / `post-switch` → the merge destination.
///
/// `pre-commit`/`post-commit` execute via the unchanged commit/squash path
/// (no gate→exec state mutation precedes the commit), but are included here so
/// the single approval prompt is byte-identical to before; the TOCTOU-covered
/// hooks (`pre-merge` onward) execute *only* from the returned plan.
///
/// `Ok(None)` ⇒ the user declined; the caller proceeds without hooks.
#[allow(clippy::too_many_arguments)]
fn approve_merge_plan(
    repo: &Repository,
    config: &UserConfig,
    feature_root: &Path,
    destination_path: &Path,
    project_id: &ProjectId,
    verify: bool,
    will_remove: bool,
    will_switch: bool,
    will_create_commit: bool,
    yes: bool,
) -> anyhow::Result<Option<ApprovedHookPlan>> {
    let pid = Some(project_id);

    // `--no-hooks` (`!verify`) selects no hook, so the gate skips the config
    // read entirely.
    if !verify {
        return Ok(Some(ApprovedHookPlan::empty()));
    }

    // Every feature-worktree hook shares one anchor: the feature worktree's
    // canonical root, the exact path `finish_after_merge` records as
    // `RemovalPlan::worktree_path` and `handle_merge` passes as the
    // `pre-merge` executor anchor, so every plan lookup is an exact match.
    // `pre-commit`/`post-commit` run via the unchanged `execute_hook` path and
    // are listed only so the single prompt is complete; their anchor is never
    // looked up.
    let mut feature_hooks = Vec::new();
    if will_create_commit {
        feature_hooks.push(HookType::PreCommit);
        feature_hooks.push(HookType::PostCommit);
    }
    feature_hooks.push(HookType::PreMerge);
    if will_remove {
        feature_hooks.push(HookType::PreRemove);
        feature_hooks.push(HookType::PostRemove);
    }

    let project_config = repo.load_project_config()?;
    let mut builder = HookPlanBuilder::new(project_config.as_ref(), config, pid);
    builder.add(feature_root, &feature_hooks);
    // `post-merge` runs in the destination. `post-switch` runs there too when
    // removing the source moves the invoking shell (the source is the current
    // worktree). Both are still selected from the source worktree's config.
    builder.add(destination_path, &[HookType::PostMerge]);
    if will_switch {
        builder.add(destination_path, &[HookType::PostSwitch]);
    }

    builder.finish().approve(pid, yes)
}

pub fn handle_merge(opts: MergeOptions<'_>) -> anyhow::Result<()> {
    let invoking_repo = Repository::current()?;
    // Load config once, run LLM setup prompt if committing, then reuse config
    let mut config = UserConfig::load().context("Failed to load config")?;
    let merge_config = config.merge(invoking_repo.project_identifier().ok().as_ref());
    if opts.flags.resolve(&merge_config).commit {
        // One-time LLM setup prompt (errors logged internally; don't block merge)
        let _ = crate::output::prompt_commit_generation(&mut config);
    }

    let env = CommandEnv::for_selector(config, opts.branch.unwrap_or("@"))?;
    // Compare actual worktree identity, not whether a selector was supplied:
    // --branch @ and a path naming the current worktree retain normal cleanup.
    // Outside every worktree (a bare repo's directory), `@` names HEAD's
    // branch's worktree, which the invoking shell isn't in, so no cd follows.
    let source_is_current = invoking_repo.current_worktree().root()? == env.worktree_path;
    let result = merge_in(opts, &env, source_is_current);
    if source_is_current {
        result
    } else {
        result.inspect_err(|_| {
            // Typed Git diagnostics render without anyhow context. Keep the
            // source visible even for rebase conflicts and interruptions.
            eprintln!(
                "{}",
                info_message(cformat!(
                    "Merge source @ <bold>{}</>",
                    format_path_for_display(&env.worktree_path)
                ))
            );
        })
    }
}

fn merge_in(
    opts: MergeOptions<'_>,
    env: &CommandEnv,
    source_is_current: bool,
) -> anyhow::Result<()> {
    let json_mode = opts.format == crate::cli::SwitchFormat::Json;
    let MergeOptions {
        target,
        flags,
        yes,
        stage,
        ..
    } = opts;
    let repo = &env.repo;
    let config = &env.config;
    // Cache current worktree for multiple queries
    let current_wt = repo.current_worktree();
    // Ahead of the branch check: mid-rebase and mid-bisect both detach HEAD, so
    // an unguarded merge blames the detached HEAD and points at `git switch`,
    // which abandons the operation instead of finishing it.
    repo.ensure_no_operation_in_progress("merge")?;
    // Merge stages on the user's behalf through the commit and squash steps, so
    // it takes their index gate here: in its own name, and ahead of the
    // approval prompts rather than partway through the flow.
    current_wt.ensure_no_unmerged_paths("merge")?;
    // Merge requires being on a branch (can't merge from detached HEAD)
    let current_branch = env.require_branch("merge")?.to_string();

    // Get effective settings (project-specific merged with global, defaults applied)
    let resolved = env.resolved();

    let ResolvedMergeFlags {
        squash,
        commit,
        rebase,
        remove,
        ff,
        verify,
    } = flags.resolve(&resolved.merge);
    let stage_mode = stage.unwrap_or(resolved.commit.stage());

    // Validate --no-commit: requires clean working tree
    if !commit {
        let dirty_files = current_wt.dirty_files()?;
        if !dirty_files.is_empty() {
            return Err(worktrunk::git::GitError::UncommittedChanges {
                action: Some("merge with --no-commit".into()),
                branch: Some(current_branch),
                force_hint: false,
                dirty_files,
            }
            .into());
        }
    }

    // --no-commit implies --no-squash
    let squash_enabled = squash && commit;

    // Get and validate target branch (must be a branch since we're updating it)
    let target_branch = repo.require_target_branch(target)?;

    // #3519: when the branch is based past the local target into the target's
    // upstream, the rewrite steps measure against the upstream (see
    // `span_upstream`) and the final fast-forward carries the local target
    // through the upstream commits by their real SHAs. That fast-forward exists
    // only while the local target is strictly behind its upstream; a target
    // that has *diverged* — its own commits AND behind — can never fast-forward
    // to this branch, so refuse up front with the real reason rather than
    // failing late in the push step. Local-only check — no fetch.
    if let Some(upstream) = repo.span_upstream(&target_branch)? {
        let target_sha = repo
            .run_command(&[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("refs/heads/{target_branch}"),
            ])?
            .trim()
            .to_string();
        let upstream_sha = repo
            .run_command(&["rev-parse", "--verify", "--end-of-options", &upstream])?
            .trim()
            .to_string();
        if repo.is_ancestor_by_sha(&target_sha, &upstream_sha)? {
            let carried = repo.count_commits(&target_branch, &upstream)?;
            let (commit_text, pronoun) = if carried == 1 {
                ("commit", "it")
            } else {
                ("commits", "them")
            };
            eprintln!(
                "{}",
                info_message(cformat!(
                    "Local <bold>{target_branch}</> is {carried} {commit_text} behind <bold>{upstream}</>; the merge fast-forwards through {pronoun}"
                ))
            );
        } else {
            return Err(worktrunk::git::GitError::MergeTargetDivergedFromUpstream {
                target_branch: target_branch.clone(),
                upstream,
            }
            .into());
        }
    }

    // Worktree for target is optional: if present we use it for safety checks and as destination.
    let target_worktree_path = repo.usable_worktree_for_branch(&target_branch)?;
    // Where `post-merge` / `post-remove` / `post-switch` run: the target
    // branch's worktree if it exists, else the primary worktree. Mirrors
    // `finish_after_merge`'s destination resolution. (Config is resolved from
    // the source worktree, not here — see `approve_merge_plan`.)
    let destination_path = match &target_worktree_path {
        Some(path) => path.clone(),
        None => repo.home_path()?,
    };

    // Quick check for command approval: will removal be attempted?
    // The authoritative guards are in `finish_after_merge`, which shares
    // `wt remove`'s checks, but we need a lightweight answer here to decide whether to include
    // pre-remove/post-remove hooks in the batch approval prompt.
    let on_target = current_branch == target_branch;
    let remove_requested = remove && !on_target;
    // Freeze the commit decision before approval so every later gate agrees
    // with the hooks shown to the user. Squash owns its commit decision and
    // staging, so it does not need this extra index simulation.
    let has_committable_changes = if commit && !squash_enabled {
        current_wt.has_committable_changes(stage_mode)?
    } else {
        false
    };
    let will_create_commit = squash_enabled || has_committable_changes;

    // Build and approve the frozen hook plan once, at the gate. Every covered
    // hook (`pre-merge` / `post-merge` / `pre-remove` / `post-remove` /
    // `post-switch`) executes only from this immutable value — re-reading the
    // (by-then-rebased / merged) on-disk config is structurally impossible.
    let project_id = repo.project_identifier()?;
    // One anchor for every feature-worktree hook: the canonical root, the same
    // value `finish_after_merge` records as `RemovalPlan::worktree_path`.
    let feature_root = current_wt.root()?;
    let plan = approve_merge_plan(
        repo,
        config,
        &feature_root,
        &destination_path,
        &project_id,
        verify,
        remove_requested,
        remove_requested && source_is_current,
        will_create_commit,
        yes,
    )?;
    let approved = plan.is_some();
    let plan = plan.unwrap_or_else(ApprovedHookPlan::empty);

    // Commit-phase gate uses the original `verify` (before the shadow below) so it can
    // distinguish --no-hooks from declined-approval; CommitOptions and handle_squash
    // need that distinction to suppress a duplicate "(--no-hooks)" line.
    let commit_hooks = HookGate::from_approval(verify, approved);

    // If commands were declined, skip hooks but continue with merge.
    // Shadow verify to gate all subsequent hook execution (pre-merge, post-merge,
    // pre-remove, post-switch) on approval.
    let verify = if approved {
        verify
    } else {
        eprintln!(
            "{}",
            info_message("Commands declined, continuing merge without hooks")
        );
        false
    };

    // One announcer for the whole command's background hooks: post-commit
    // (from auto-commit or squash), post-remove + post-switch (from worktree
    // removal), and post-merge share a single `◎ Running …` line flushed at
    // the end.
    //
    // Every background hook runs in the worktree it is anchored on, and only
    // post-commit is anchored on the feature worktree (the other three anchor
    // on the destination). A merge that removes that worktree therefore
    // reaches the flush with post-commit's anchor gone, so the removal reports
    // it via `HookAnnouncer::mark_worktree_removed` and the flush drops that
    // pipeline rather than spawning it into a path whose git discovery would
    // walk up to the primary worktree.
    //
    // There is no earlier moment to spawn it. Between the commit and the
    // removal the worktree is rebased and runs `pre-merge`, and a background
    // pipeline there would race both. post-commit still runs where the
    // worktree survives — `--no-remove`, merging on the target branch, merging
    // from the primary worktree — and on `wt step commit` / `wt step squash`.
    let mut announcer = HookAnnouncer::new(repo, false);

    // The project commit-append is gated independently of hook approval:
    // declining it drops only the append, never the (possibly already-approved)
    // hooks. Mirrors the standalone `wt step commit` path via the shared gate.
    let llm_configured = env
        .config
        .commit_generation(Some(&project_id))
        .is_configured();
    let project_append = if commit && will_create_commit && llm_configured {
        approve_commit_template_append(&env.context(yes))?
    } else {
        None
    };
    let guidance = PreApprovedGuidance::Resolved(project_append);

    // Only confirmed stages are reported on failure. In particular cleanup
    // stays unknown until finish_after_merge records its removal decision.
    #[derive(Default, serde::Serialize)]
    struct MergeProgress<'a> {
        branch: &'a str,
        target: &'a str,
        committed: bool,
        squashed: bool,
        rebased: bool,
        merged: bool,
        removed: Option<bool>,
    }
    let mut progress = MergeProgress {
        branch: &current_branch,
        target: &target_branch,
        ..MergeProgress::default()
    };
    let operation = (|| -> anyhow::Result<()> {
        // Handle uncommitted changes (skip if --no-commit) - track whether commit occurred
        progress.committed = if has_committable_changes {
            let ctx = env.context(yes);
            let mut options = CommitOptions::new(&ctx);
            options.target_branch = Some(&target_branch);
            options.hooks = commit_hooks;
            options.stage_mode = stage_mode;
            options.show_no_squash_note = true;
            options.guidance = guidance.clone();

            let _ = options.commit(&mut announcer).map_err(|failure| {
                progress.committed = failure.result.is_some();
                failure.error
            })?;
            true // Committed directly
        } else {
            false // No dirty changes or --no-commit
        };

        // Squash commits if enabled - track whether squashing occurred.
        // Pass `commit_hooks` (not the shadowed `verify`) so handle_squash gets the
        // --no-hooks vs declined-approval distinction.
        progress.squashed = if squash_enabled {
            matches!(
                super::step::squash::handle_squash_in(
                    env,
                    Some(&target_branch),
                    yes,
                    commit_hooks,
                    Some(stage_mode),
                    &mut announcer,
                    guidance,
                )
                .map_err(|failure| {
                    progress.squashed = matches!(
                        failure.result.as_deref(),
                        Some(super::step::SquashResult::Squashed { .. })
                    );
                    failure.error
                })?,
                super::step::SquashResult::Squashed { .. }
            )
        } else {
            false
        };

        // Rebase onto target - track whether rebasing occurred
        progress.rebased = if rebase {
            // Auto-rebase onto target
            matches!(
                super::step::handle_rebase(repo, Some(&target_branch))?,
                super::step::RebaseResult::Rebased { .. }
            )
        } else {
            // --no-rebase preserves the graph produced by the commit/squash stages
            // above. Merge commits in that graph are valid as long as the target
            // can fast-forward to the final tip.
            let target_ref = format!("refs/heads/{target_branch}");
            let target_sha = repo
                .run_command(&["rev-parse", "--verify", "--end-of-options", &target_ref])?
                .trim()
                .to_string();
            let source_sha = current_wt
                .run_command(&["rev-parse", "--verify", "HEAD"])?
                .trim()
                .to_string();
            if !repo.is_ancestor_by_sha(&target_sha, &source_sha)? {
                return Err(worktrunk::git::GitError::NotRebased {
                    target_branch: target_branch.clone(),
                }
                .into());
            }
            false // Rebase skipped; the graph produced by earlier stages remains
        };

        // Run pre-merge checks unless --no-hooks was specified
        // Do this after commit/squash/rebase to validate the final state that will be pushed
        if verify {
            let ctx = env.context(yes);
            let mut vars = TemplateVars::new().with_target(&target_branch);
            if let Some(p) = target_worktree_path.as_deref() {
                vars = vars.with_target_worktree_path(p);
            }
            execute_planned_hook(
                &plan,
                &feature_root,
                &ctx,
                HookType::PreMerge,
                &vars.as_extra_vars(),
                FailureStrategy::FailFast,
                crate::output::pre_hook_display_path(ctx.worktree_path),
            )?;
        }

        // Merge to target branch
        let operations = Some(MergeOperations {
            committed: progress.committed,
            squashed: progress.squashed,
            rebased: progress.rebased,
        });
        let pushed = if !ff {
            // Create a merge commit on the target branch via commit-tree + update-ref
            handle_no_ff_merge(repo, Some(&target_branch), operations, &current_branch)
        } else {
            // Fast-forward push to target branch
            handle_push(
                repo,
                Some(&target_branch),
                PushKind::MergeFastForward,
                operations,
            )
        };
        pushed.map_err(|failure| {
            progress.merged = failure.result.is_some();
            failure.error
        })?;
        progress.merged = true;

        let removed = finish_after_merge(
            repo,
            config,
            env,
            &mut announcer,
            FinishAfterMergeArgs {
                current_branch: &current_branch,
                source_is_current,
                target_branch: &target_branch,
                target_worktree_path: target_worktree_path.as_deref(),
                remove,
                verify,
                yes,
                plan: &plan,
            },
        )
        .map_err(|failure| {
            progress.removed = failure.result.map(|result| *result);
            failure.error
        })?;
        progress.removed = Some(removed);

        announcer.flush()?;

        Ok(())
    })();
    if json_mode {
        print_json(&progress)?;
    }
    operation
}
