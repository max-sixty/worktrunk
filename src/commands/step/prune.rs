//! `wt step prune` — remove worktrees and branches integrated into the default branch.
//!
//! Live-path concurrency: candidate checks fan out on the rayon pool and
//! stream results to the main thread, which queues per-candidate jobs
//! (removals and skip lines) in scan-completion order onto a worker pool
//! sized like rayon's ([`RemovalJob`]). Checks, background removals, and
//! their pre-remove hooks run concurrently. The output lock excludes other
//! removals and skip messages only while foreground/current removals own
//! terminal output ([`removal_needs_write`]).
//! Repository operations coordinate the narrower
//! Git worktree-registry reads and teardowns themselves, so status checks,
//! fsmonitor shutdown, and trash renames still overlap. One FIFO queue carrying
//! both removals and skip lines means a single worker (`RAYON_NUM_THREADS=1`)
//! reproduces the serial total order the deterministic-output tests pin.
//!
//! A removal that fails concerns its own candidate, so the others go on, as the
//! targets of `wt remove` do. Failures are reported once the queue has drained,
//! followed by the candidates left in place. Two things flip an abort flag that
//! drains the remaining queue unexecuted: a failed check, since checks read
//! repository state every candidate depends on, and a signal wt receives, which
//! also stops admission before the running hooks finish. The current worktree is
//! removed last, after the fan-out, because its removal cd's the shell to the
//! primary. Completed removals travel with execution errors through the worker
//! channel, so a failure preserves confirmed results in the final command
//! response.

use crate::commands::command_executor::ForegroundStdin;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context;
use color_print::cformat;
use crossbeam_channel as chan;
use rayon::prelude::*;
use worktrunk::HookType;
use worktrunk::config::{Approvals, ProjectConfig, ProjectId, UserConfig};
use worktrunk::git::{
    BranchDeletionMode, ErrorExt, GitError, IntegrationReason, RefSnapshot, Repository,
    WorktreeInfo, WorktrunkError,
};
use worktrunk::path::format_path_for_display;
use worktrunk::styling::{
    eprintln, format_with_gutter, hint_message, info_message, println, success_message,
    warning_message,
};
use worktrunk::trace::Span;

use crate::output::{CommandFailure, CommandResult, print_json};

use super::super::hook_plan::{ApprovedHookPlan, HookPlan, HookPlanBuilder};
use super::super::hooks::HookAnnouncer;
use super::super::repository_ext::{RemoveTarget, RepositoryCliExt};
use super::super::worktree::{BranchFate, RemovalPlan};
use crate::output::{BackgroundFallbackMode, RemovalExecution, handle_remove_output};

/// A candidate worktree or branch selected for removal.
#[derive(Clone)]
struct Candidate {
    /// Original index in `check_items` (for deterministic output ordering)
    check_idx: usize,
    /// Branch name (None for detached HEAD worktrees)
    branch: Option<String>,
    /// Display label: branch name or abbreviated commit SHA
    label: String,
    /// Worktree path (for detached worktrees and stale metadata)
    path: Option<PathBuf>,
    /// Current worktree, other worktree, branch-only, or stale detached metadata
    kind: CandidateKind,
    /// Whether the removal deletes `branch`. The kind is a plan, not an
    /// outcome: a branch a sibling worktree still has checked out is retained,
    /// so a worktree candidate can take the worktree and leave the branch
    /// standing. The summary counts this rather than the kind, so it never
    /// reports a branch the run deliberately kept.
    ///
    /// Starts as the scan's prediction (what the dry run prints); on the live
    /// path [`record_fate`](Self::record_fate) replaces it with the executed
    /// [`BranchFate`], so a deletion the CAS refused mid-run is counted as
    /// retained, not as the plan hoped.
    deletes_branch: bool,
    /// The executed fate, kept whole for `--format=json`'s `branch_outcome`.
    /// `None` on the dry-run path, which runs no removal to have an outcome —
    /// that path reports `branch_deleted`, its prediction, instead.
    fate: Option<BranchFate>,
}

impl Candidate {
    /// Record what a removal actually did to the branch, replacing the scan's
    /// prediction. Both fields move together — `deletes_branch` is what the
    /// summary counts, `fate` what `--format=json` names — so they are set
    /// here rather than at each call site.
    fn record_fate(&mut self, fate: BranchFate) {
        self.deletes_branch = fate.deleted();
        self.fate = Some(fate);
    }

    /// What to call the candidate where nothing else identifies it. Several
    /// detached worktrees can share a commit, and so a label.
    fn name(&self) -> String {
        match (&self.branch, &self.path) {
            (None, Some(path)) => format_path_for_display(path),
            _ => self.label.clone(),
        }
    }

    /// Error context for `try_remove` failures: distinguishes branch-only
    /// removals (no worktree exists) from worktree removals.
    fn removal_context(&self) -> String {
        match self.kind {
            CandidateKind::BranchOnly => format!("removing branch {}", self.label),
            CandidateKind::StaleDetached => format!("pruning stale worktree for {}", self.label),
            CandidateKind::Current | CandidateKind::Other => {
                format!("removing worktree for {}", self.label)
            }
        }
    }
}

/// Why the run failed at one candidate.
struct RemovalFailure {
    check_idx: usize,
    /// The candidate's name, and whether it was removed before the failure, as
    /// when a `post-remove` hook can't run. `None` for a failed check.
    candidate: Option<(String, bool)>,
    error: anyhow::Error,
}

/// What became of the candidates.
#[derive(Default)]
struct Outcomes {
    removed: Vec<Candidate>,
    /// Those a failure or an aborted run left in place.
    left: Vec<Candidate>,
    failures: Vec<RemovalFailure>,
}

impl Outcomes {
    fn record(&mut self, mut candidate: Candidate, result: CommandResult<Option<BranchFate>>) {
        let (fate, error) = match result {
            Ok(fate) => (fate, None),
            Err(failure) => (failure.result.and_then(|fate| *fate), Some(failure.error)),
        };
        let failed = error.is_some();
        if let Some(error) = error {
            self.failures.push(RemovalFailure {
                check_idx: candidate.check_idx,
                candidate: Some((candidate.name(), fate.is_some())),
                error: error.context(candidate.removal_context()),
            });
        }
        if let Some(fate) = fate {
            candidate.record_fate(fate);
            self.removed.push(candidate);
        } else if failed {
            self.left.push(candidate);
        }
    }
}

/// The current-worktree candidate held back until every other removal ran
/// (its removal cd's the shell to the primary), with its scan-time plan.
type DeferredCurrent = (Candidate, Option<RemovalPlan>);

/// One unit of work for the removal workers, queued in scan-completion order.
///
/// Skip lines ride the same queue as removals so that with a single worker
/// (`RAYON_NUM_THREADS=1`) prune's per-candidate output keeps one total
/// order — the property the deterministic-output tests pin. With more
/// workers, whole lines from different candidates interleave freely: a skip
/// is a single line, and removal output may span lines but names its branch
/// on each (one `eprintln!` writes one line under one stderr lock).
enum RemovalJob {
    /// Execute a removal via [`try_remove`] and report the outcome.
    Remove {
        candidate: Candidate,
        /// Boxed to keep the variants near parity
        /// (`clippy::large_enum_variant` — `RemovalPlan` is large).
        plan: Box<Option<RemovalPlan>>,
    },
    /// Print an already-formatted skip line.
    PrintSkip(String),
}

#[derive(Clone, Copy)]
enum CandidateKind {
    Current,
    Other,
    BranchOnly,
    StaleDetached,
}

impl CandidateKind {
    fn as_str(&self) -> &'static str {
        match self {
            CandidateKind::Current => "current",
            CandidateKind::Other => "worktree",
            CandidateKind::BranchOnly => "branch_only",
            CandidateKind::StaleDetached => "stale_worktree",
        }
    }
}

/// Where a candidate originated, used to drive integration checks and dry-run labels.
enum CheckSource {
    /// Stale worktree entry: git calls it prunable once its `.git` is gone
    Prunable { wt_idx: usize },
    /// Linked worktree
    Linked { wt_idx: usize },
    /// Local branch without a worktree entry
    Orphan,
}

struct CheckItem {
    integration_ref: String,
    source: CheckSource,
}

/// Per-candidate context displayed only in dry-run output.
struct DryRunInfo {
    reason_desc: String,
    effective_target: String,
    suffix: &'static str,
}

/// Build a human-readable count like "3 worktrees & branches".
///
/// Worktree + branch is the default pair (matching progress messages'
/// "worktree & branch" pattern). Unpaired items listed separately.
///
/// Counts what each removal took, not what its kind selected — see
/// [`Candidate::deletes_branch`]. A branch a sibling checkout retained leaves
/// only its worktree, and a retained branch whose worktree was stale metadata
/// leaves only the pruned entry, which reads the same as any other stale
/// entry ("Pruned 1 worktree", matching the `pruned` line above it).
fn prune_summary(candidates: &[Candidate]) -> String {
    let mut worktree_with_branch = 0usize;
    let mut worktree_only = 0usize;
    let mut branch_only = 0usize;
    for c in candidates {
        match &c.kind {
            CandidateKind::BranchOnly if c.deletes_branch => branch_only += 1,
            // Nothing but the stale worktree entry went. An orphan branch
            // that kept its branch never reaches here — with no worktree
            // entry it removed nothing, and `try_remove` excludes the no-op
            // from the removed list entirely.
            CandidateKind::BranchOnly => worktree_only += 1,
            // A stale detached worktree never has a branch.
            CandidateKind::StaleDetached => worktree_only += 1,
            CandidateKind::Current | CandidateKind::Other => {
                if c.deletes_branch {
                    worktree_with_branch += 1;
                } else {
                    worktree_only += 1;
                }
            }
        }
    }
    let mut parts = Vec::new();
    if worktree_with_branch > 0 {
        let noun = if worktree_with_branch == 1 {
            "worktree & branch"
        } else {
            "worktrees & branches"
        };
        parts.push(format!("{worktree_with_branch} {noun}"));
    }
    if worktree_only > 0 {
        let noun = if worktree_only == 1 {
            "worktree"
        } else {
            "worktrees"
        };
        parts.push(format!("{worktree_only} {noun}"));
    }
    if branch_only > 0 {
        let noun = if branch_only == 1 {
            "branch"
        } else {
            "branches"
        };
        parts.push(format!("{branch_only} {noun}"));
    }
    parts.join(", ")
}

/// Loop-invariant context for [`try_remove`]: every field is identical at
/// both call sites in [`step_prune`] — the removal workers and the deferred
/// current worktree (only the `Candidate` varies). Built once and passed by
/// reference.
struct RemovalContext<'a> {
    repo: &'a Repository,
    foreground: bool,
    /// `--reap`: kill processes under each removed worktree first.
    reap: bool,
    hook_plan: &'a ApprovedHookPlan,
    /// Keeps background removal output and skip messages out of a foreground
    /// spinner's terminal window. Shared guards do not serialize background
    /// removals or their hooks. Repository mutation coordination belongs to
    /// the registry accessors and the safe-ref deletion coordinator.
    output_lock: &'a RwLock<()>,
}

/// Which removals must hold the write side of [`RemovalContext::output_lock`]
/// instead of joining the parallel (read-side) fan-out:
///
/// - **`--foreground` worktree removals** — the foreground path runs a TTY
///   trash-cleanup spinner, and concurrent spinners would fight over the
///   cursor.
/// - **The current worktree** — deferred until after the fan-out drains and
///   run alone; write for uniformity with its post-switch hooks.
///
/// Called with the plan in hand, so it asks what the removal will do rather
/// than predicting from the candidate's shape: a `BranchOnly` plan runs neither
/// a hook body nor a spinner, whatever selected it. `StaleDetached` never
/// reaches here — [`try_remove`] prunes its entry and returns.
///
/// Everything else fans out on the read side, including pre-remove hooks.
/// The Git worktree-registry calls inside those removals take their own
/// repository-scoped lock; see [`prune_worktree_entry`](Repository::prune_worktree_entry).
/// Safe branch deletions serialize ref mutation independently of terminal output.
fn removal_needs_write(kind: CandidateKind, plan: &RemovalPlan, ctx: &RemovalContext<'_>) -> bool {
    if matches!(kind, CandidateKind::Current) {
        return true;
    }
    match plan {
        // The foreground worktree cleanup owns the terminal spinner.
        RemovalPlan::Worktree { .. } => ctx.foreground,
        RemovalPlan::BranchOnly { .. } => false,
    }
}

/// Try to remove a candidate immediately. A confirmed removal returns its fate,
/// including through a late hook failure; a successful no-op returns `None`.
/// The caller carries completion and execution error together.
///
/// `plan` is the scan-time `prepare_worktree_removal` result from
/// [`check_one`]; only `StaleDetached` candidates arrive without one (their
/// entry is pruned directly here — there is nothing to plan). Scan-time plans
/// may be stale by execution; the pre-rename `ensure_clean` and the
/// branch-delete CAS re-validate what matters — and the returned
/// [`BranchFate`] is how a CAS
/// refusal reaches the summary.
fn try_remove(
    candidate: &Candidate,
    plan: Option<RemovalPlan>,
    ctx: &RemovalContext<'_>,
) -> CommandResult<Option<BranchFate>> {
    let _span = Span::new(format!("prune-remove:{}", candidate.label));

    // Cancellation may arrive while this admitted job waits for terminal output.
    // Check after acquiring it, before either stale-entry or planned mutation.
    let needs_write = plan
        .as_ref()
        .is_some_and(|plan| removal_needs_write(candidate.kind, plan, ctx));
    // These guards protect (), so poison cannot corrupt shared data.
    let (_read, _write) = if needs_write {
        (
            None,
            Some(ctx.output_lock.write().unwrap_or_else(|e| e.into_inner())),
        )
    } else {
        (
            Some(ctx.output_lock.read().unwrap_or_else(|e| e.into_inner())),
            None,
        )
    };
    #[cfg(unix)]
    worktrunk::signal_forwarder::check_cancelled()?;

    if matches!(candidate.kind, CandidateKind::StaleDetached) {
        // Name the stale entry rather than sweeping the repository, so a
        // sibling whose directory is merely absent right now (unmounted
        // volume, half-finished `mv`) keeps its registration. `gather_check_items`
        // never selects a locked worktree, so the prune refuses one only when
        // the lock was taken after the scan.
        let path = candidate
            .path
            .as_deref()
            .context("stale detached candidate has no worktree path")?;
        ctx.repo.prune_worktree_entry(path)?;
        // A stale detached entry has no branch to delete.
        return Ok(Some(BranchFate::NotAttempted));
    }

    let plan = plan.context("candidate arrived without a removal plan")?;
    let mut announcer = HookAnnouncer::new(ctx.repo, true);
    // `SynchronousForNonCurrent`: a rename-failure fallback completes inline,
    // so the candidate counts as removed only once the worktree and branch
    // are actually gone — before the final summary prints.
    let execution = if ctx.foreground {
        RemovalExecution::Foreground
    } else {
        RemovalExecution::Background(BackgroundFallbackMode::SynchronousForNonCurrent)
    };
    let stdin = if needs_write {
        ForegroundStdin::Inherit
    } else {
        ForegroundStdin::Closed
    };
    // A branch-only candidate whose ref was not deleted removed nothing,
    // unless it also pruned a stale worktree entry. Apply that same rule to
    // successful outcomes and confirmed partial outcomes carried by errors.
    let completed_fate = |fate: BranchFate| {
        if !fate.deleted()
            && matches!(
                plan,
                RemovalPlan::BranchOnly {
                    prune_entry: None,
                    ..
                }
            )
        {
            None
        } else {
            Some(fate)
        }
    };
    crate::commands::remove::maybe_reap_result(&plan, ctx.reap);
    let fate = handle_remove_output(&plan, execution, stdin, ctx.hook_plan, true, &mut announcer)
        .map_err(|failure| failure.map_result(completed_fate))?;
    let completed = completed_fate(fate);
    announcer
        .flush()
        .map_err(|error| CommandFailure::with_result(error, completed))?;
    Ok(completed)
}

/// One candidate skipped because its project hooks aren't yet approved.
/// Carries enough context for the end-of-run hint to print a per-candidate
/// `wt -C <path> remove` line and annotate candidates whose resolved project
/// config differs from the invoking worktree's (so the user knows `wt config
/// approvals add` from current can't approve their hooks).
struct SkippedApproval {
    /// `Some` for candidates whose plan removes a worktree (the only
    /// `(approval required)` source — branch-only plans and stale-detached
    /// entries run no hooks).
    path: Option<PathBuf>,
    /// True when the candidate's resolved project config doesn't match the
    /// invoking worktree's bytes — `wt config approvals add` from current
    /// approves only invoking's templates, so this candidate needs the
    /// per-worktree `wt -C <path> remove` form to surface its own hooks.
    differs: bool,
}

/// Per-item parallel work output: integration verdict plus the two filters
/// that decide whether the item becomes a candidate (matches `wt remove`'s
/// gate) or gets skipped with a "younger than" message.
struct CheckOutcome {
    effective_target: String,
    reason: Option<IntegrationReason>,
    /// Removal plan from `prepare_worktree_removal` — the same gate `wt
    /// remove` uses, computed here on the parallel scan so `try_remove`
    /// doesn't re-derive it (a `git status` per worktree) at removal time.
    /// Planning is pure (a stale entry's prune rides the plan as
    /// `prune_entry`; execution performs it), which is what lets this scan
    /// double as `--dry-run` and plan every source. `None` means not
    /// removable (dirty, locked, primary, or partway through a git operation —
    /// filtered silently, never reported as "younger than") — except detached
    /// stale entries, which need no plan: `try_remove` prunes them directly.
    plan: Option<RemovalPlan>,
    /// Whether the item passed the removability gate (see `plan`).
    removable: bool,
    /// A worktree inside this item's directory, which keeps the item. Unlike
    /// dirty or locked, `wt list` doesn't show it, so the scan reports the skip.
    contains_worktree: Option<PathBuf>,
    /// What the removal takes, carried onto [`Candidate::deletes_branch`].
    deletes_branch: bool,
    /// `Some(_)` if `min_age` is set and the age could be resolved; the
    /// caller compares against `min_age_duration` to decide on the skip.
    age: Option<Duration>,
}

/// One check item's full parallel work: integration + removability + age.
#[allow(clippy::too_many_arguments)]
fn check_one(
    item: &CheckItem,
    repo: &Repository,
    snapshot: &RefSnapshot,
    integration_target: &str,
    worktrees: &[WorktreeInfo],
    current_path: &Path,
    deletion_mode: BranchDeletionMode,
    min_age_duration: Duration,
    ref_write_times: &RefWriteTimes,
    now_secs: u64,
) -> anyhow::Result<CheckOutcome> {
    let _span = Span::new(format!("prune-check:{}", item.integration_ref));
    let (effective_target, reason) =
        repo.integration_reason(snapshot, &item.integration_ref, integration_target)?;
    if reason.is_none() {
        return Ok(CheckOutcome {
            effective_target,
            reason,
            plan: None,
            removable: false,
            contains_worktree: None,
            deletes_branch: false,
            age: None,
        });
    }
    // A detached stale entry can't be planned — `prepare_worktree_removal`'s
    // stale-entry fallback needs a branch to fall back to — and needs no plan:
    // `try_remove` prunes the entry directly. It still gets that fallback's
    // check: an entry whose registration holds staged changes or an operation
    // partway through stays, and so does one the check fails on.
    let stale_detached = match &item.source {
        CheckSource::Prunable { wt_idx } if worktrees[*wt_idx].branch.is_none() => {
            Some(&worktrees[*wt_idx])
        }
        _ => None,
    };
    let planned = if stale_detached.is_some() {
        None
    } else {
        Some(match &item.source {
            CheckSource::Orphan => repo.prepare_worktree_removal(
                RemoveTarget::BranchOnly(item.integration_ref.clone()),
                deletion_mode,
                false,
                current_path,
                Some(worktrees),
                Some(snapshot),
            ),
            CheckSource::Linked { wt_idx } | CheckSource::Prunable { wt_idx } => {
                let wt = &worktrees[*wt_idx];
                repo.prepare_worktree_removal(
                    // The scan already knows which worktree this is; naming it
                    // by branch would re-resolve to git's first-listed
                    // checkout, which for a duplicated branch is a different
                    // worktree — and for a stale entry is the live one. A
                    // `WorktreePath` target degrades to branch-only deletion
                    // when the entry is prunable, so a stale entry plans its
                    // prune.
                    RemoveTarget::WorktreePath(wt.path.clone()),
                    deletion_mode,
                    false,
                    current_path,
                    Some(worktrees),
                    Some(snapshot),
                )
            }
        })
    };
    // A paused rebase or a bisect can leave a clean worktree on an integrated
    // commit while its branch isn't merged, or its bisect isn't finished: HEAD
    // says nothing about the work. Removing the worktree would destroy the
    // operation's state, so keep it, as a stale entry holding one is kept
    // (`Repository::stale_worktree_work`). A check that fails keeps the item.
    let mid_operation = match &item.source {
        CheckSource::Linked { wt_idx } => {
            let wt = repo.worktree_at(&worktrees[*wt_idx].path);
            !matches!(wt.operation_in_progress(), Ok(None))
        }
        CheckSource::Prunable { .. } | CheckSource::Orphan => false,
    };
    // Prune picks its own targets, so it leaves one whose directory holds
    // another worktree: removing it would take along a worktree prune didn't
    // pick. `wt remove` and `wt merge` remove such a worktree when named, if
    // the nested one holds no work; planning refuses it otherwise. A lookup
    // that fails keeps the item, like a plan that fails.
    let (plan, contains_worktree) = match planned {
        None => (None, None),
        Some(Ok(_)) if mid_operation => (None, None),
        Some(Ok(plan)) => {
            let nested = plan
                .removed_worktree_path()
                .map(|path| repo.worktree_nested_in(path));
            match nested {
                None | Some(Ok(None)) => (Some(plan), None),
                Some(found) => (None, found.ok().flatten()),
            }
        }
        Some(Err(error)) => match error.downcast_ref::<GitError>() {
            Some(GitError::RemovalLosesWork { nested, .. }) => (None, nested.clone()),
            _ => (None, None),
        },
    };
    let removable = match stale_detached {
        Some(wt) => matches!(repo.stale_worktree_work(&wt.path), Ok(None)),
        None => plan.is_some(),
    };
    let deletes_branch = plan.as_ref().is_some_and(RemovalPlan::deletes_branch);
    let age = if min_age_duration > Duration::ZERO {
        match &item.source {
            CheckSource::Linked { wt_idx } => {
                Some(worktree_age(repo, &worktrees[*wt_idx], now_secs)?)
            }
            CheckSource::Orphan => Some(orphan_branch_age(
                repo,
                &item.integration_ref,
                ref_write_times,
                now_secs,
            )?),
            CheckSource::Prunable { .. } => None,
        }
    } else {
        None
    };
    Ok(CheckOutcome {
        effective_target,
        reason,
        plan,
        removable,
        contains_worktree,
        deletes_branch,
        age,
    })
}

/// Build the metadata fields a [`Candidate`] needs from a check item, shared
/// by the dry-run and live-removal paths.
fn candidate_fields(
    item: &CheckItem,
    repo: &Repository,
    worktrees: &[WorktreeInfo],
    current_root: &Path,
) -> (
    String,
    Option<String>,
    Option<PathBuf>,
    CandidateKind,
    &'static str,
) {
    match &item.source {
        CheckSource::Linked { wt_idx } => {
            let wt = &worktrees[*wt_idx];
            let label = wt.branch.clone().unwrap_or_else(|| {
                let short = repo.short_sha(&wt.head).unwrap_or_else(|_| wt.head.clone());
                format!("(detached {short})")
            });
            let wt_path = dunce::canonicalize(&wt.path).unwrap_or_else(|_| wt.path.clone());
            let kind = if wt_path == *current_root {
                CandidateKind::Current
            } else {
                CandidateKind::Other
            };
            let branch = if wt.detached { None } else { wt.branch.clone() };
            (label, branch, Some(wt.path.clone()), kind, "")
        }
        CheckSource::Prunable { wt_idx } => {
            let wt = &worktrees[*wt_idx];
            let label = wt.branch.clone().unwrap_or_else(|| {
                let short = repo.short_sha(&wt.head).unwrap_or_else(|_| wt.head.clone());
                format!("(detached {short})")
            });
            match &wt.branch {
                // The stale entry's own path, so the removal targets it rather
                // than re-resolving the branch to whichever worktree git lists
                // first — which, for a branch this one duplicates, is a live
                // worktree the prune never selected.
                Some(branch) => (
                    label,
                    Some(branch.clone()),
                    Some(wt.path.clone()),
                    CandidateKind::BranchOnly,
                    " (stale)",
                ),
                None => (
                    label,
                    None,
                    Some(wt.path.clone()),
                    CandidateKind::StaleDetached,
                    " (stale)",
                ),
            }
        }
        CheckSource::Orphan => (
            item.integration_ref.clone(),
            Some(item.integration_ref.clone()),
            None,
            CandidateKind::BranchOnly,
            " (branch only)",
        ),
    }
}

/// Walk the worktree list — and, when `include_orphans` is true, the local
/// branch list — to build the set of candidates whose integration status needs
/// checking.
///
/// Returns the items in a deterministic order: worktree entries first
/// (preserving `worktrees` order), then orphan branches.
fn gather_check_items(
    repo: &Repository,
    worktrees: &[WorktreeInfo],
    default_branch: Option<&str>,
    include_orphans: bool,
) -> anyhow::Result<Vec<CheckItem>> {
    let mut check_items: Vec<CheckItem> = Vec::new();
    let is_bare = repo.is_bare().context("checking whether repo is bare")?;

    for (idx, wt) in worktrees.iter().enumerate() {
        if wt.locked.is_some() {
            continue;
        }

        if let Some(branch) = &wt.branch
            && default_branch == Some(branch.as_str())
        {
            continue;
        }

        // Unborn worktrees (`git worktree add --orphan`, HEAD = null OID)
        // have no commits to integrate, so `integration_reason` would abort
        // the whole prune scan with `fatal: Needed a single revision` from
        // `git rev-parse` on the unborn branch. Skip them — they're never
        // auto-prunable.
        if !wt.has_commits() {
            continue;
        }

        if wt.is_prunable() {
            let integration_ref = wt.branch.clone().unwrap_or_else(|| wt.head.clone());
            check_items.push(CheckItem {
                integration_ref,
                source: CheckSource::Prunable { wt_idx: idx },
            });
            continue;
        }

        // Skip the main worktree: `git worktree list` puts it first (a
        // documented guarantee), so no per-worktree `git rev-parse` probe is
        // needed. Bare repos have no main worktree — `list_worktrees()`
        // filters the bare entry, leaving only linked worktrees — so the
        // default-branch check above is their primary guard.
        if idx == 0 && !is_bare {
            continue;
        }

        let integration_ref = match &wt.branch {
            Some(b) if !wt.detached => b.clone(),
            _ => wt.head.clone(),
        };

        check_items.push(CheckItem {
            integration_ref,
            source: CheckSource::Linked { wt_idx: idx },
        });
    }

    if include_orphans {
        // Track branches seen via worktree entries so we don't double-count
        // them in the orphan branch scan below.
        let seen_branches: HashSet<&str> = worktrees
            .iter()
            .filter_map(|wt| wt.branch.as_deref())
            .collect();
        // `git branch -d` refuses to delete these, so they aren't orphans here
        // either, though the worktree list doesn't name them.
        let awaited = repo.branches_awaited_by_operations()?;
        for branch in repo.all_branches().context("listing branches")? {
            if seen_branches.contains(branch.as_str()) || awaited.contains_key(&branch) {
                continue;
            }
            if default_branch == Some(branch.as_str()) {
                continue;
            }
            check_items.push(CheckItem {
                integration_ref: branch,
                source: CheckSource::Orphan,
            });
        }
    }

    Ok(check_items)
}

/// Resolve the age of a linked worktree from filesystem metadata.
///
/// Tries `git_dir.created()` first; on filesystems that don't track creation
/// time (e.g. older ext4) falls back to the `commondir` mtime, which git
/// touches when the worktree is first created. A worktree with neither counts
/// as new, so the guard skips it rather than prune one it can't age.
fn worktree_age(repo: &Repository, wt: &WorktreeInfo, now_secs: u64) -> anyhow::Result<Duration> {
    let wt_tree = repo.worktree_at(&wt.path);
    let git_dir = wt_tree.git_dir().context("resolving worktree git dir")?;
    let metadata = fs::metadata(&git_dir).context("Failed to read worktree git dir")?;
    let created = metadata
        .created()
        .or_else(|_| fs::metadata(git_dir.join("commondir")).and_then(|m| m.modified()));

    let created_epoch = created
        .ok()
        .and_then(|created| created.duration_since(std::time::UNIX_EPOCH).ok());
    Ok(created_epoch.map_or(Duration::ZERO, |created| {
        Duration::from_secs(now_secs.saturating_sub(created.as_secs()))
    }))
}

/// Resolve the age of an orphan branch from when its oldest reflog entry was
/// written.
///
/// That is the entry's own timestamp, not the committer date of the commit it
/// points at: `git branch <name> main` on a days-old tip creates a new branch,
/// and aging it by the commit would prune it before the guard saw it as young.
/// `--date=unix` renders each entry's selector as `<name>@{<epoch>}`, and git
/// forbids `@{` inside a ref name, so the last `@{` opens the timestamp.
///
/// A branch with no reflog entries is aged by [`RefWriteTimes`] instead.
/// `core.logAllRefUpdates` defaults to whether the repository is bare as seen
/// from where git runs, so in a bare repository only a ref written from inside
/// a linked worktree gets a reflog: `git clone --bare`, a `git fetch` into
/// `refs/heads/*`, and `wt switch --create` run from the bare directory all
/// leave none. Expiry (`git gc`) can also empty a reflog.
fn orphan_branch_age(
    repo: &Repository,
    branch: &str,
    ref_write_times: &RefWriteTimes,
    now_secs: u64,
) -> anyhow::Result<Duration> {
    let ref_name = format!("refs/heads/{branch}");
    let stdout = repo.run_command(&[
        "reflog",
        "show",
        "--no-show-signature",
        "--date=unix",
        "--format=%gd",
        &ref_name,
        "--",
    ])?;
    let created_epoch = match stdout.trim().lines().last() {
        Some(selector) => selector
            .rsplit_once("@{")
            .and_then(|(_, epoch)| epoch.strip_suffix('}'))
            .and_then(|epoch| epoch.parse::<u64>().ok())
            .with_context(|| format!("parsing reflog selector {selector:?}"))?,
        None => ref_write_times.epoch(branch)?,
    };
    Ok(Duration::from_secs(now_secs.saturating_sub(created_epoch)))
}

/// When git last wrote the storage holding each orphan branch's ref, read
/// once before the scan fans out.
///
/// Git replaces ref storage by renaming a new file into place, so a file's
/// mtime is its last write, and the branch it holds existed by then. An age
/// measured from it is never older than the branch, so the guard errs toward
/// keeping it. Which file holds the ref depends on the backend:
///
/// - **files** (the default): a loose `refs/heads/<branch>` shadows
///   `packed-refs`. Creating or updating a ref writes it loose, including from
///   `git fetch`, while `git clone` writes `packed-refs`. `git pack-refs` (run
///   by `git gc`) and deleting any packed ref rewrite `packed-refs` whole,
///   which makes every packed branch young again and delays its pruning by up
///   to `--min-age`.
/// - **reftable**: tables hold many refs, and every ref update rewrites
///   `reftable/tables.list`, so a branch counts as no older than the
///   repository's last ref update.
///
/// Prune's own removals are among those rewrites, and they run while the scan
/// is still checking later candidates, so the times are captured before any
/// removal starts. The loose refs are read before the shared file: a
/// concurrent `git pack-refs` that packs a loose ref in between leaves that
/// branch dated by the rewritten `packed-refs`, never by an older one.
struct RefWriteTimes {
    /// Loose `refs/heads/<branch>` mtimes, for the orphan branches that have one.
    loose: HashMap<String, u64>,
    /// The `packed-refs` or `reftable/tables.list` mtime, if the file exists.
    shared: Option<u64>,
}

impl RefWriteTimes {
    fn capture(repo: &Repository, check_items: &[CheckItem]) -> anyhow::Result<Self> {
        let reftable = repo.config_value("extensions.refStorage")?.as_deref() == Some("reftable");
        let orphans = check_items
            .iter()
            .filter(|item| matches!(item.source, CheckSource::Orphan))
            .map(|item| item.integration_ref.as_str());
        Self::read(repo.git_common_dir(), reftable, orphans)
    }

    /// Read the times for `branches` from a git common directory whose refs
    /// use the reftable backend if `reftable`, else the files backend.
    fn read<'a>(
        common_dir: &Path,
        reftable: bool,
        branches: impl IntoIterator<Item = &'a str>,
    ) -> anyhow::Result<Self> {
        let mut loose = HashMap::new();
        if !reftable {
            for branch in branches {
                if let Some(epoch) = mtime_epoch(&common_dir.join("refs/heads").join(branch))? {
                    loose.insert(branch.to_string(), epoch);
                }
            }
        }
        let shared = if reftable {
            common_dir.join("reftable").join("tables.list")
        } else {
            common_dir.join("packed-refs")
        };
        Ok(Self {
            loose,
            shared: mtime_epoch(&shared)?,
        })
    }

    /// The Unix epoch of the last write to `branch`'s ref storage.
    fn epoch(&self, branch: &str) -> anyhow::Result<u64> {
        self.loose
            .get(branch)
            .copied()
            .or(self.shared)
            .with_context(|| format!("finding the ref storage for branch {branch}"))
    }
}

/// A file's mtime as a Unix epoch, or `None` if the file doesn't exist.
fn mtime_epoch(path: &Path) -> anyhow::Result<Option<u64>> {
    match fs::metadata(path).and_then(|metadata| metadata.modified()) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        modified => {
            let modified = modified.with_context(|| format!("reading {}", path.display()))?;
            Ok(Some(
                modified.duration_since(std::time::UNIX_EPOCH)?.as_secs(),
            ))
        }
    }
}

/// The `Skipped` line for an item whose checkout holds another worktree.
fn nesting_skip(label: &str, nested: &Path) -> String {
    info_message(cformat!(
        "Skipped <bold>{label}</> (contains worktree @ {})",
        format_path_for_display(nested)
    ))
    .to_string()
}

/// Render dry-run output (text or JSON) and the `Skipped (younger than ...)`
/// trailer. Returns once printing is complete; the caller exits early.
fn render_dry_run(
    mut dry_run_info: Vec<(Candidate, DryRunInfo)>,
    mut skipped_young: Vec<String>,
    mut skipped_nesting: Vec<String>,
    min_age: &str,
    format: crate::cli::SwitchFormat,
) -> anyhow::Result<()> {
    // Sort by original check order for deterministic output regardless of
    // channel completion order.
    dry_run_info.sort_by_key(|(c, _)| c.check_idx);

    if format == crate::cli::SwitchFormat::Json {
        let items: Vec<serde_json::Value> = dry_run_info
            .iter()
            .map(|(c, info)| {
                serde_json::json!({
                    "branch": c.branch,
                    "path": c.path,
                    "kind": c.kind.as_str(),
                    "branch_deleted": c.deletes_branch,
                    "reason": info.reason_desc,
                    "target": info.effective_target,
                })
            })
            .collect();
        return print_json(&items);
    }

    // The human preview mirrors the `--format=json` plan above (the worktrees
    // that would be removed), so it goes to stdout. The skipped-young caveat and
    // the "nothing to remove" no-op below are narration the json omits — they
    // stay on stderr. See /writing-user-outputs.
    let mut dry_candidates = Vec::new();
    for (candidate, info) in dry_run_info {
        println!(
            "{}",
            info_message(cformat!(
                "<bold>{}</>{} — {} {}",
                candidate.label,
                info.suffix,
                info.reason_desc,
                info.effective_target
            ))
        );
        dry_candidates.push(candidate);
    }

    // Report skipped worktrees (after candidates, before summary).
    // Sort for deterministic output regardless of channel completion order.
    skipped_young.sort();
    if !skipped_young.is_empty() {
        let names = skipped_young
            .iter()
            .map(|n| cformat!("<bold>{n}</>"))
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!(
            "{}",
            info_message(format!("Skipped {names} (younger than {min_age})"))
        );
    }
    skipped_nesting.sort();
    for line in &skipped_nesting {
        eprintln!("{line}");
    }

    if dry_candidates.is_empty() {
        if skipped_young.is_empty() && skipped_nesting.is_empty() {
            eprintln!("{}", info_message("No merged worktrees to remove"));
        }
        return Ok(());
    }
    println!(
        "{}",
        hint_message(format!(
            "{} would be removed (dry run)",
            prune_summary(&dry_candidates)
        ))
    );
    Ok(())
}

/// Build the pessimistic hook plan up front — every linked worktree in
/// `check_items` × `pre-remove`/`post-remove`, plus the primary × `post-switch`
/// when the current worktree appears in `check_items`. The actual scan may
/// narrow this set; the pessimistic shape is what lets `try_remove` stream
/// without a final approval gate, and what the per-hook approval-state queries
/// resolve against (every hook is selected from the invoking worktree's
/// `.config/wt.toml`, whatever its anchor).
///
/// Only `Linked` items can plan a worktree removal, the one plan that runs
/// hooks. `Orphan` items name no worktree, and a `Prunable` entry plans a pure
/// branch deletion, or nothing at all when it is detached.
fn build_pessimistic_plan(
    repo: &Repository,
    check_items: &[CheckItem],
    worktrees: &[WorktreeInfo],
    current_root: &Path,
    project_config: Option<&ProjectConfig>,
    user_config: &UserConfig,
    project_id: Option<&ProjectId>,
) -> anyhow::Result<HookPlan> {
    let mut builder = HookPlanBuilder::new(project_config, user_config, project_id);
    let mut has_current = false;
    for item in check_items {
        let CheckSource::Linked { wt_idx } = &item.source else {
            continue;
        };
        let wt = &worktrees[*wt_idx];
        builder.add(&wt.path, &[HookType::PreRemove, HookType::PostRemove]);
        let wt_path = dunce::canonicalize(&wt.path).unwrap_or_else(|_| wt.path.clone());
        if wt_path == *current_root {
            has_current = true;
        }
    }
    if has_current {
        let primary = repo.home_path()?;
        builder.add(&primary, &[HookType::PostSwitch]);
    }
    Ok(builder.finish())
}

/// Project commands for one hook type that aren't yet approved for this
/// project. Empty means either no project commands exist for that hook, or
/// they're all approved — in both cases the hook doesn't gate any candidate.
fn unapproved_for_hook(
    repo: &Repository,
    hook_type: HookType,
    project_config: Option<&ProjectConfig>,
    user_config: &UserConfig,
    project_id: Option<&ProjectId>,
    approvals: &Approvals,
) -> Vec<String> {
    let Ok(home) = repo.home_path() else {
        return Vec::new();
    };
    let mut b = HookPlanBuilder::new(project_config, user_config, project_id);
    b.add(&home, &[hook_type]);
    b.finish()
        .unapproved_project_commands(approvals, project_id)
}

/// Remove worktrees and branches integrated into the default branch.
///
/// Handles four cases: live worktrees with branches (removed, and branch deleted
/// unless kept), detached HEAD worktrees (directory removed, no branch to delete),
/// stale worktree entries (pruned, and branch deleted unless kept), and orphan
/// branches without worktrees (deleted unless branches are kept).
/// Skips the main/primary worktree, locked worktrees, and worktrees younger than
/// `min_age`. Removes the current worktree last to trigger cd to primary.
pub fn step_prune(
    dry_run: bool,
    yes: bool,
    min_age: &str,
    removal: &crate::cli::RemovalFlags,
    format: crate::cli::SwitchFormat,
) -> anyhow::Result<()> {
    let min_age_duration =
        humantime::parse_duration(min_age).context("Invalid --min-age duration")?;
    crate::commands::remove::reject_reap_off_unix(removal.reap)?;
    let verify = removal.hooks.resolve();

    let repo = Repository::current()?;
    let config = UserConfig::load().context("Failed to load config")?;
    let project_id_owned = repo.project_identifier().ok();
    let project_id = project_id_owned.as_ref();
    // `--[no-]delete-branch` over `[remove] delete-branch`, resolved as
    // `wt remove` resolves it.
    let deletion_mode =
        BranchDeletionMode::from_flags(!removal.delete_branch(&config, project_id), false);

    // Capture once at command entry. Reused for every per-branch
    // `integration_reason` probe later in this function.
    let snapshot = repo.capture_refs().context("capturing repository refs")?;

    // Pass the local default branch (e.g. "main") directly — `integration_reason`
    // ORs over local + upstream internally, so a branch merged into either side
    // counts as integrated.
    let integration_target = repo
        .default_branch()
        .context("cannot determine default branch")?;

    let worktrees = repo.list_worktrees().context("listing worktrees")?;
    let current_root = repo
        .current_worktree()
        .root()
        .context("resolving current worktree root")?
        .to_path_buf();
    let current_root = dunce::canonicalize(&current_root).unwrap_or(current_root);
    let now_secs = worktrunk::utils::epoch_now();

    let default_branch = repo.default_branch();

    // Broad set of things that might be prunable. The parallel pass below
    // narrows this down via integration + removability + age, leaving the
    // exact worktrees prune will attempt to remove for the hook approval gate.
    // Deleting the branch is an orphan's only action, so keeping branches
    // skips orphan enumeration altogether.
    let check_items = {
        let _span = Span::new("prune-gather");
        gather_check_items(
            &repo,
            worktrees,
            default_branch.as_deref(),
            !deletion_mode.should_keep(),
        )?
    };
    // Read before any removal, since prune's own deletions rewrite the files
    // these times come from.
    let ref_write_times =
        RefWriteTimes::capture(&repo, &check_items).context("reading ref write times")?;

    let mut skipped_young: Vec<String> = Vec::new();
    let mut skipped_nesting: Vec<String> = Vec::new();

    // Streaming dry-run path: scans run in parallel, results are collected and
    // sorted for deterministic output. No removals, no approval — just print.
    if dry_run {
        let scan_span = Span::new("prune-scan");
        let dry_run_info: Vec<(Candidate, DryRunInfo)> = std::thread::scope(|s| {
            let (tx, rx) = chan::unbounded::<(usize, anyhow::Result<CheckOutcome>)>();
            // Pre-shadow with references so `move` on s.spawn moves only `tx`
            // (so it's dropped when the spawn ends and `rx` can terminate),
            // while the heavy state stays borrowed and remains usable by the
            // main thread.
            let repo_ref = &repo;
            let snapshot_ref = &snapshot;
            let check_items_ref = &check_items;
            let integration_target_ref = integration_target.as_str();
            let current_path_ref = current_root.as_path();
            let ref_write_times_ref = &ref_write_times;
            s.spawn(move || {
                check_items_ref
                    .par_iter()
                    .enumerate()
                    .for_each(|(idx, item)| {
                        let outcome = check_one(
                            item,
                            repo_ref,
                            snapshot_ref,
                            integration_target_ref,
                            worktrees,
                            current_path_ref,
                            deletion_mode,
                            min_age_duration,
                            ref_write_times_ref,
                            now_secs,
                        );
                        let _ = tx.send((idx, outcome));
                    });
            });

            let mut info = Vec::new();
            for (idx, outcome) in &rx {
                let outcome = outcome.context("checking branch integration")?;
                let Some(reason) = outcome.reason else {
                    continue;
                };
                let item = &check_items[idx];
                if !outcome.removable {
                    if let Some(nested) = &outcome.contains_worktree {
                        let (label, ..) = candidate_fields(item, &repo, worktrees, &current_root);
                        skipped_nesting.push(nesting_skip(&label, nested));
                    }
                    continue;
                }
                let (label, branch, path, kind, suffix) =
                    candidate_fields(item, &repo, worktrees, &current_root);
                if let Some(age) = outcome.age
                    && age < min_age_duration
                {
                    skipped_young.push(label);
                    continue;
                }
                info.push((
                    Candidate {
                        check_idx: idx,
                        branch,
                        label,
                        path,
                        kind,
                        deletes_branch: outcome.deletes_branch,
                        fate: None,
                    },
                    DryRunInfo {
                        reason_desc: reason.description().to_string(),
                        effective_target: outcome.effective_target,
                        suffix,
                    },
                ));
            }
            anyhow::Ok(info)
        })?;
        drop(scan_span);
        return render_dry_run(
            dry_run_info,
            skipped_young,
            skipped_nesting,
            min_age,
            format,
        );
    }

    // Live path: prune NEVER prompts for hook approval inline. Streaming
    // would otherwise deadlock against an approval prompt the moment the
    // first positive arrives, so instead:
    //
    //   * With `--no-hooks`: no hooks run, so project config and approvals
    //     are not loaded (matches `wt remove --no-hooks`).
    //   * With `--yes`: every project command is auto-approved, the plan
    //     runs in full (matches `wt remove --yes`).
    //   * Without `--yes`: already-approved project commands run; a
    //     candidate whose hooks include any unapproved project command is
    //     SKIPPED with `(approval required)` and a hint to pre-approve
    //     (`wt config approvals add`) or remove individually
    //     (`wt -C <wt> remove`). Unapproved hooks never run silently.
    let (
        hook_plan,
        pre_remove_unapproved,
        post_remove_unapproved,
        post_switch_unapproved,
        invoking_project_bytes,
    ) = if !verify {
        (
            ApprovedHookPlan::empty(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        )
    } else {
        let project_config = repo.load_project_config()?;
        let pessimistic_plan = build_pessimistic_plan(
            &repo,
            &check_items,
            worktrees,
            &current_root,
            project_config.as_ref(),
            &config,
            project_id,
        )?;
        if yes {
            // `approve(pid, true)` cannot return None and never prompts.
            let hook_plan = pessimistic_plan
                .approve(project_id, true)?
                .unwrap_or_else(ApprovedHookPlan::empty);
            (hook_plan, Vec::new(), Vec::new(), Vec::new(), None)
        } else {
            let approvals = Approvals::load().context("Failed to load approvals")?;
            let pre_remove_unapproved = unapproved_for_hook(
                &repo,
                HookType::PreRemove,
                project_config.as_ref(),
                &config,
                project_id,
                &approvals,
            );
            let post_remove_unapproved = unapproved_for_hook(
                &repo,
                HookType::PostRemove,
                project_config.as_ref(),
                &config,
                project_id,
                &approvals,
            );
            let post_switch_unapproved = unapproved_for_hook(
                &repo,
                HookType::PostSwitch,
                project_config.as_ref(),
                &config,
                project_id,
                &approvals,
            );
            // Drops project entries whose commands aren't all approved. The
            // skip-for-approval check below ensures any candidate reaching
            // `try_remove` already has its hooks fully approved.
            let hook_plan = pessimistic_plan.approve_readonly(&approvals, project_id);
            // The invoking worktree's project-config bytes — load once so the per-
            // candidate "(different hooks on branch)" annotation in the skip hint
            // can compare each candidate's resolved project config against this
            // baseline. Byte-equal is approximate (whitespace differences flag too)
            // but the result drives a hint, not behavior.
            let invoking_project_bytes = repo
                .project_config_path()
                .ok()
                .flatten()
                .and_then(|p| std::fs::read(p).ok());
            (
                hook_plan,
                pre_remove_unapproved,
                post_remove_unapproved,
                post_switch_unapproved,
                invoking_project_bytes,
            )
        }
    };
    let mut skipped_approval: Vec<SkippedApproval> = Vec::new();

    let output_lock = RwLock::new(());
    let removal_ctx = RemovalContext {
        repo: &repo,
        foreground: removal.foreground,
        reap: removal.reap,
        hook_plan: &hook_plan,
        output_lock: &output_lock,
    };
    // Flipped by a failed check or an interrupt: the rest of the queue drains
    // without executing, and the error propagates after the workers finish.
    let abort = AtomicBool::new(false);

    // Streaming live path: scans run in parallel and the main thread queues a
    // job for each result as it arrives — a "Skipped ..." line or a removal.
    // Removals execute concurrently on the worker pool (read side of
    // `output_lock`; the exceptional candidates take the write side — see
    // `removal_needs_write`). The current worktree is the one exception to
    // the fan-out: its removal cd's to the primary, so defer it until last.
    let scan_span = Span::new("prune-scan");
    // The checks read the git config while the workers delete branches.
    let config_cleanup = repo.defer_branch_config_cleanup();
    let (mut outcomes, deferred_current) = std::thread::scope(|s| {
        let (tx, rx) = chan::unbounded::<(usize, anyhow::Result<CheckOutcome>)>();
        // Pre-shadow with references so `move` on s.spawn moves only `tx`
        // (so it's dropped when the spawn ends and `rx` can terminate),
        // while the heavy state stays borrowed and remains usable by the
        // main thread.
        let repo_ref = &repo;
        let snapshot_ref = &snapshot;
        let check_items_ref = &check_items;
        let integration_target_ref = integration_target.as_str();
        let current_path_ref = current_root.as_path();
        let ref_write_times_ref = &ref_write_times;
        s.spawn(move || {
            check_items_ref
                .par_iter()
                .enumerate()
                .for_each(|(idx, item)| {
                    let outcome = check_one(
                        item,
                        repo_ref,
                        snapshot_ref,
                        integration_target_ref,
                        worktrees,
                        current_path_ref,
                        deletion_mode,
                        min_age_duration,
                        ref_write_times_ref,
                        now_secs,
                    );
                    let _ = tx.send((idx, outcome));
                });
        });

        // Removal workers, sized like the scan's rayon pool so
        // `RAYON_NUM_THREADS=1` serializes removals too (deterministic
        // output for tests). Results flow back on `done_rx`; the channel
        // closes once every worker has drained the job queue and exited,
        // so draining it below also waits out all in-flight printing.
        let (job_tx, job_rx) = chan::unbounded::<RemovalJob>();
        let (done_tx, done_rx) =
            chan::unbounded::<(Candidate, Option<CommandResult<Option<BranchFate>>>)>();
        let abort_ref = &abort;
        let removal_ctx_ref = &removal_ctx;
        // Empty check_items → zero workers, correctly: no jobs can queue.
        let workers = rayon::current_num_threads().min(check_items.len());
        for _ in 0..workers {
            let job_rx = job_rx.clone();
            let done_tx = done_tx.clone();
            s.spawn(move || {
                for job in job_rx {
                    match job {
                        RemovalJob::Remove { candidate, plan } => {
                            // Leave it once the run is aborting; queued skip
                            // lines below still print — they were discovered
                            // before that.
                            if abort_ref.load(Ordering::Relaxed) {
                                if done_tx.send((candidate, None)).is_err() {
                                    return;
                                }
                                continue;
                            }
                            let result = try_remove(&candidate, *plan, removal_ctx_ref);
                            if let Err(failure) = &result
                                && failure.error.interrupt_signal().is_some()
                            {
                                abort_ref.store(true, Ordering::Relaxed);
                            }
                            if done_tx.send((candidate, Some(result))).is_err() {
                                return;
                            }
                        }
                        RemovalJob::PrintSkip(line) => {
                            // Hold the read side so a skip line can't
                            // land inside a write-side removal's
                            // exclusive output window (spinner).
                            let _read = removal_ctx_ref
                                .output_lock
                                .read()
                                .unwrap_or_else(|e| e.into_inner());
                            eprintln!("{line}");
                        }
                    }
                }
            });
        }
        drop(job_rx);
        drop(done_tx);

        let mut deferred_current: Option<DeferredCurrent> = None;
        let mut outcomes = Outcomes::default();
        for (idx, outcome) in &rx {
            // A failed check stops new removals, but drain both channels
            // so the response retains every removal already completed.
            let outcome = match outcome.context("checking branch integration") {
                Ok(outcome) => outcome,
                Err(error) => {
                    // The other checks usually fail for the same reason, so
                    // the first speaks for them.
                    if !abort_ref.swap(true, Ordering::Relaxed) {
                        outcomes.failures.push(RemovalFailure {
                            check_idx: idx,
                            candidate: None,
                            error,
                        });
                    }
                    continue;
                }
            };
            let Some(_reason) = outcome.reason else {
                continue;
            };
            let item = &check_items[idx];
            if !outcome.removable {
                if let Some(nested) = &outcome.contains_worktree {
                    let (label, ..) = candidate_fields(item, &repo, worktrees, &current_root);
                    let line = nesting_skip(&label, nested);
                    let _ = job_tx.send(RemovalJob::PrintSkip(line.clone()));
                    skipped_nesting.push(line);
                }
                continue;
            }
            let (label, branch, path, kind, _suffix) =
                candidate_fields(item, &repo, worktrees, &current_root);
            if let Some(age) = outcome.age
                && age < min_age_duration
            {
                let line = info_message(cformat!(
                    "Skipped <bold>{label}</> (younger than {min_age})"
                ))
                .to_string();
                let _ = job_tx.send(RemovalJob::PrintSkip(line));
                skipped_young.push(label);
                continue;
            }
            // Keyed on the plan, not the candidate's shape: only a
            // worktree removal runs `pre-remove`/`post-remove`. Branch-
            // only plans and detached stale entries run no hooks.
            let needs_approval = match &outcome.plan {
                Some(RemovalPlan::Worktree { .. }) => {
                    !pre_remove_unapproved.is_empty()
                        || !post_remove_unapproved.is_empty()
                        || (matches!(kind, CandidateKind::Current)
                            && !post_switch_unapproved.is_empty())
                }
                Some(RemovalPlan::BranchOnly { .. }) | None => false,
            };
            if needs_approval {
                let line = info_message(cformat!("Skipped <bold>{label}</> (approval required)"))
                    .to_string();
                let _ = job_tx.send(RemovalJob::PrintSkip(line));
                let differs = path.as_deref().is_some_and(|wt_path| {
                    let candidate_bytes = Repository::at(wt_path)
                        .and_then(|candidate_repo| candidate_repo.project_config_path())
                        .ok()
                        .flatten()
                        .and_then(|p| std::fs::read(p).ok());
                    candidate_bytes != invoking_project_bytes
                });
                skipped_approval.push(SkippedApproval { path, differs });
                continue;
            }
            let candidate = Candidate {
                check_idx: idx,
                label,
                branch,
                path,
                kind,
                deletes_branch: outcome.deletes_branch,
                fate: None,
            };
            if matches!(candidate.kind, CandidateKind::Current) {
                deferred_current = Some((candidate, outcome.plan));
            } else {
                let _ = job_tx.send(RemovalJob::Remove {
                    candidate,
                    plan: Box::new(outcome.plan),
                });
            }
        }
        drop(job_tx);

        for (candidate, result) in &done_rx {
            match result {
                Some(result) => outcomes.record(candidate, result),
                None => outcomes.left.push(candidate),
            }
        }
        (outcomes, deferred_current)
    });
    drop(config_cleanup);
    drop(scan_span);

    // Deterministic order for `--format=json` regardless of which worker
    // finished first (the dry-run path sorts the same way); the deferred
    // current worktree stays last.
    outcomes.removed.sort_by_key(|c| c.check_idx);
    // Remove deferred current worktree last (cd-to-primary happens here)
    if let Some((current, plan)) = deferred_current {
        if abort.load(Ordering::Relaxed) {
            outcomes.left.push(current);
        } else {
            let result = try_remove(&current, plan, &removal_ctx);
            outcomes.record(current, result);
        }
    }
    let Outcomes {
        removed,
        mut left,
        mut failures,
    } = outcomes;
    left.sort_by_key(|c| c.check_idx);

    // Workers finish in any order. The scan's order keeps the output, and which
    // failure decides the exit status, the same from run to run.
    failures.sort_by_key(|failure| failure.check_idx);

    // main prints the interrupt as it ends the process. Each removal it stopped
    // carries it, and those that had already removed a worktree say what
    // remains, so the rest are printed here; a bare interrupt prints nothing.
    let interrupted = failures
        .iter()
        .position(|failure| failure.error.interrupt_signal().is_some())
        .map(|index| failures.remove(index).error);
    for failure in &failures {
        if let Some((name, removed)) = &failure.candidate
            && failure.error.interrupt_signal().is_none()
        {
            let headline = if *removed {
                cformat!("Failed after removing <bold>{name}</>:")
            } else {
                cformat!("Failed to remove <bold>{name}</>:")
            };
            eprintln!("{}", warning_message(headline));
        }
        crate::print_command_error(&failure.error);
    }

    if format == crate::cli::SwitchFormat::Json {
        let items: Vec<serde_json::Value> = removed
            .iter()
            .map(|c| {
                serde_json::json!({
                    "branch": c.branch,
                    "path": c.path,
                    "kind": c.kind.as_str(),
                    "branch_outcome": c.fate.map(|f| f.json_outcome()),
                })
            })
            .collect();
        print_json(&items)?;
    } else {
        if removed.is_empty() {
            if left.is_empty()
                && failures.is_empty()
                && interrupted.is_none()
                && skipped_young.is_empty()
                && skipped_approval.is_empty()
                && skipped_nesting.is_empty()
            {
                eprintln!("{}", info_message("No merged worktrees to remove"));
            }
        } else {
            eprintln!(
                "{}",
                success_message(format!("Pruned {}", prune_summary(&removed)))
            );
        }
    }

    if !left.is_empty() {
        let labels: Vec<String> = left
            .iter()
            .map(|c| cformat!("<bold>{}</>", c.name()))
            .collect();
        eprintln!(
            "{}",
            warning_message(format!("Not removed: {}", labels.join(", ")))
        );
    }

    if !skipped_approval.is_empty() {
        for block in approval_hint_blocks(
            &pre_remove_unapproved,
            &post_remove_unapproved,
            &post_switch_unapproved,
            &skipped_approval,
        ) {
            eprintln!("{}", hint_message(block.headline));
            eprintln!("{}", format_with_gutter(&block.body, None));
        }
    }

    if let Some(error) = interrupted {
        return Err(error);
    }
    // The first failure decides the exit status.
    match failures.into_iter().next() {
        Some(failure) => Err(failure.error.context(WorktrunkError::AlreadyDisplayed)),
        None => Ok(()),
    }
}

/// One headline+gutter pair for the `(approval required)` end-of-run hint.
struct ApprovalHintBlock {
    headline: String,
    body: String,
}

/// Build the headline+gutter pairs for `(approval required)` skips: a
/// `wt config approvals add` block listing the unapproved templates from the
/// invoking worktree's config, and a per-worktree `wt -C <path> remove` block
/// for the skipped candidates. Candidates whose resolved project config differs
/// from the invoking worktree get a `(different hooks on branch)` annotation —
/// `wt config approvals add` from current approves only current's templates,
/// so the per-worktree form is the only path for them.
fn approval_hint_blocks(
    pre_remove: &[String],
    post_remove: &[String],
    post_switch: &[String],
    skipped: &[SkippedApproval],
) -> Vec<ApprovalHintBlock> {
    let mut blocks = Vec::new();
    let templates: Vec<String> = [
        ("pre-remove", pre_remove),
        ("post-remove", post_remove),
        ("post-switch", post_switch),
    ]
    .into_iter()
    .flat_map(|(hook, ts)| ts.iter().map(move |t| format!("{hook}: {t}")))
    .collect();
    if !templates.is_empty() {
        blocks.push(ApprovalHintBlock {
            headline: cformat!(
                "Pre-approve hooks for the current worktree with <underline>wt config approvals add</>:"
            ),
            body: templates.join("\n"),
        });
    }
    let wt_lines: Vec<String> = skipped
        .iter()
        .filter_map(|s| {
            let path = s.path.as_ref()?;
            let display = format_path_for_display(path);
            let suffix = if s.differs {
                " (different hooks on branch)"
            } else {
                ""
            };
            Some(format!("wt -C {display} remove{suffix}"))
        })
        .collect();
    if !wt_lines.is_empty() {
        let lead = if templates.is_empty() {
            "Remove"
        } else {
            "Or remove"
        };
        blocks.push(ApprovalHintBlock {
            headline: format!("{lead} specific worktrees individually:"),
            body: wt_lines.join("\n"),
        });
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(kind: CandidateKind, label: &str) -> Candidate {
        Candidate {
            check_idx: 0,
            branch: Some(label.to_string()),
            label: label.to_string(),
            path: None,
            kind,
            deletes_branch: !matches!(kind, CandidateKind::StaleDetached),
            fate: None,
        }
    }

    #[test]
    fn ref_write_times_follow_the_ref_backend() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let write = |relative: &str, epoch: u64| {
            let path = dir.path().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::File::create(&path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(epoch))
                .unwrap();
        };
        write("packed-refs", 100);
        write("refs/heads/loose", 200);
        write("refs/heads/nested/loose", 300);
        write("reftable/tables.list", 400);

        // A loose ref shadows `packed-refs`, which dates every other branch.
        let files =
            RefWriteTimes::read(dir.path(), false, ["loose", "nested/loose", "packed"]).unwrap();
        let epochs = ["loose", "nested/loose", "packed"].map(|branch| files.epoch(branch).unwrap());
        assert_eq!(epochs, [200, 300, 100]);

        // Reftable keeps no per-ref files, so a stray loose file is not read.
        let reftable = RefWriteTimes::read(dir.path(), true, ["loose"]).unwrap();
        assert_eq!(reftable.epoch("loose").unwrap(), 400);

        // With neither a loose ref nor shared storage, nothing dates the branch.
        let empty = worktrunk::testing::tempdir().unwrap();
        let none = RefWriteTimes::read(empty.path(), false, ["gone"]).unwrap();
        assert_eq!(
            none.epoch("gone").unwrap_err().to_string(),
            "finding the ref storage for branch gone"
        );
    }

    #[test]
    fn removal_context_distinguishes_branch_only_from_worktree() {
        assert_eq!(
            candidate(CandidateKind::BranchOnly, "orphan").removal_context(),
            "removing branch orphan"
        );
        assert_eq!(
            candidate(CandidateKind::Other, "feature").removal_context(),
            "removing worktree for feature"
        );
        assert_eq!(
            candidate(CandidateKind::Current, "feature").removal_context(),
            "removing worktree for feature"
        );
        assert_eq!(
            candidate(CandidateKind::StaleDetached, "gone").removal_context(),
            "pruning stale worktree for gone"
        );
    }

    #[test]
    fn approval_hint_blocks_list_templates_and_per_worktree_paths() {
        let skipped = vec![
            SkippedApproval {
                path: Some(PathBuf::from("/wt/a")),
                differs: false,
            },
            SkippedApproval {
                path: Some(PathBuf::from("/wt/b")),
                differs: true,
            },
        ];
        let blocks = approval_hint_blocks(
            &["echo pre".to_string()],
            &[],
            &["echo switch".to_string()],
            &skipped,
        );
        // Strip ANSI so the snapshot stays readable; the underline-styling
        // contract is pinned separately by
        // `approval_hint_headline_uses_underline_for_command_suggestion`.
        use ansi_str::AnsiStr;
        let rendered: Vec<String> = blocks
            .iter()
            .map(|b| format!("[{}]\n{}", b.headline.ansi_strip(), b.body))
            .collect();
        insta::assert_snapshot!(rendered.join("\n---\n"), @r"
        [Pre-approve hooks for the current worktree with wt config approvals add:]
        pre-remove: echo pre
        post-switch: echo switch
        ---
        [Or remove specific worktrees individually:]
        wt -C /wt/a remove
        wt -C /wt/b remove (different hooks on branch)
        ");
    }

    #[test]
    fn approval_hint_headline_uses_underline_for_command_suggestion() {
        let blocks = approval_hint_blocks(
            &["echo pre".to_string()],
            &[],
            &[],
            &[SkippedApproval {
                path: Some(PathBuf::from("/wt/a")),
                differs: false,
            }],
        );
        // The styling guide mandates `<underline>` for commands in hints.
        // Building the expected substring through the same `cformat!` macro
        // sidesteps hardcoded escape codes while still catching a regression
        // to backticks or `<bold>`.
        let expected = cformat!("<underline>wt config approvals add</>");
        assert!(
            blocks[0].headline.contains(&expected),
            "command must be wrapped in underline styling; got: {:?}",
            blocks[0].headline
        );
    }

    #[test]
    fn approval_hint_blocks_drop_template_block_when_no_templates() {
        let skipped = vec![SkippedApproval {
            path: Some(PathBuf::from("/wt/x")),
            differs: false,
        }];
        let blocks = approval_hint_blocks(&[], &[], &[], &skipped);
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0].headline,
            "Remove specific worktrees individually:"
        );
        assert_eq!(blocks[0].body, "wt -C /wt/x remove");
    }

    #[test]
    fn prune_summary_counts_each_candidate_kind() {
        let mut detached = candidate(CandidateKind::Other, "det");
        detached.branch = None;
        detached.deletes_branch = false;
        let candidates = [
            candidate(CandidateKind::Other, "feat-a"),
            candidate(CandidateKind::Other, "feat-b"),
            detached,
            candidate(CandidateKind::StaleDetached, "gone"),
            candidate(CandidateKind::BranchOnly, "orphan"),
        ];
        // 2 worktree+branch, 2 detached (one live + one stale), 1 branch-only.
        assert_eq!(
            prune_summary(&candidates),
            "2 worktrees & branches, 2 worktrees, 1 branch"
        );
    }

    /// A branch a sibling worktree still has checked out is retained, so the
    /// removal takes only the worktree — a live one for `Other`, a stale entry
    /// for `BranchOnly`. Counting the kind instead would report branches that
    /// are still there.
    #[test]
    fn prune_summary_counts_a_retained_branch_as_worktree_only() {
        let mut shared_worktree = candidate(CandidateKind::Other, "shared");
        shared_worktree.deletes_branch = false;
        let mut shared_stale = candidate(CandidateKind::BranchOnly, "shared-stale");
        shared_stale.deletes_branch = false;
        assert_eq!(prune_summary(&[shared_worktree]), "1 worktree");
        assert_eq!(prune_summary(&[shared_stale]), "1 worktree");
    }
}
