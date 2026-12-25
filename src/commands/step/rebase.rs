//! `wt step rebase` — rebase onto target branch (also used by `wt merge`).

use anyhow::Context;
use color_print::cformat;
use worktrunk::git::{CommandError, ErrorExt, InProgressOperation, Repository};
use worktrunk::styling::{eprintln, info_message, progress_message, success_message};

use super::super::repository_ext::RepositoryCliExt;

/// Result of a rebase operation
pub enum RebaseResult {
    /// Rebase occurred. `fast_forward` distinguishes the two flavors.
    Rebased { target: String, fast_forward: bool },
    /// Already up-to-date with target branch
    UpToDate(String),
}

/// Handle shared rebase workflow (used by `wt step rebase` and `wt merge`)
pub fn handle_rebase(repo: &Repository, target: Option<&str>) -> anyhow::Result<RebaseResult> {
    let wt = repo.current_worktree();

    // Refuse before reading ancestry: a worktree stopped mid-rebase has HEAD
    // detached on a linear extension of the target, so the up-to-date check
    // below would report success over a tree that still holds conflict markers.
    repo.ensure_no_operation_in_progress("rebase")?;

    // Get and validate target ref (any commit-ish for rebase)
    let integration_target = repo.require_target_ref(target)?;
    // #3519: when the branch's history extends past the local target into the
    // target's upstream, rebase onto the upstream instead — replaying the span
    // onto the stale local ref would duplicate commits the upstream already
    // contains under new SHAs.
    //
    // A target amended or rebased since it was pushed has the same shape, but
    // its upstream holds the old version. Rebasing onto that would leave the
    // branch as it is and report success, so its own commits go onto the new
    // version. An old commit with no new version may be this branch's own.
    let mut fork_point_ref = None;
    let integration_target = match repo.span_upstream(&integration_target)? {
        None => integration_target,
        Some(upstream) => match repo.rewritten_target(&integration_target, &upstream)? {
            None => upstream,
            Some(rewritten) if rewritten.missing.is_empty() => {
                let commits = if rewritten.replaced == 1 {
                    "commit"
                } else {
                    "commits"
                };
                eprintln!(
                    "{}",
                    info_message(cformat!(
                        "<bold>{integration_target}</> was rewritten since this branch was built on it; leaving out {} old {commits}, up to <dim>{}</>",
                        rewritten.replaced,
                        repo.short_sha(&rewritten.base)?
                    ))
                );
                fork_point_ref = Some(format!("refs/heads/{integration_target}"));
                integration_target
            }
            Some(rewritten) => {
                return Err(worktrunk::git::GitError::RebaseTargetRewritten {
                    target_branch: integration_target,
                    base: repo.short_sha(&rewritten.base)?,
                    missing: rewritten.missing,
                }
                .into());
            }
        },
    };

    let git_target = fork_point_ref.as_deref().unwrap_or(&integration_target);

    // Check if already up-to-date (linear extension of target, no merge commits)
    if repo.is_rebased_onto(git_target)? {
        return Ok(RebaseResult::UpToDate(integration_target));
    }

    // Check if this is a fast-forward or true rebase
    let head_sha = wt.run_command(&["rev-parse", "HEAD"])?.trim().to_string();
    let merge_base = repo
        .merge_base(&head_sha, git_target)?
        .context("Cannot rebase: no common ancestor with target branch")?;
    let is_fast_forward = merge_base == head_sha;

    // Only show progress for true rebases (fast-forwards are instant)
    if !is_fast_forward {
        eprintln!(
            "{}",
            progress_message(cformat!("Rebasing onto <bold>{integration_target}</>..."))
        );
    }

    // `--no-update-refs` overrides `rebase.updateRefs`, which would also move
    // other local branches stacked in the rebased range; a worktree's rebase
    // rewrites only its own branch.
    //
    // `--fork-point` starts from the target's old version, by the same reflog
    // lookup as `rewritten_target`, which checked what that leaves out.
    let mut args = vec!["rebase", "--no-update-refs"];
    if fork_point_ref.is_some() {
        args.push("--fork-point");
    }
    args.extend(["--end-of-options", git_target]);
    let rebase_result = wt.run_command(&args);

    // If rebase failed, classify the failure (stopped partway vs other).
    if let Err(e) = rebase_result {
        let state = repo.operation_in_progress()?;
        let is_rebasing = matches!(state, Some(InProgressOperation::Rebase));
        return Err(classify_rebase_failure(e, is_rebasing, &integration_target));
    }

    // Verify rebase completed successfully (safety check for edge cases)
    if repo.operation_in_progress()?.is_some() {
        return Err(worktrunk::git::GitError::RebaseConflict {
            target_branch: integration_target,
            git_output: String::new(),
        }
        .into());
    }

    // Success
    let msg = if is_fast_forward {
        cformat!("Fast-forwarded to <bold>{integration_target}</>")
    } else {
        cformat!("Rebased onto <bold>{integration_target}</>")
    };
    eprintln!("{}", success_message(msg));

    Ok(RebaseResult::Rebased {
        target: integration_target,
        fast_forward: is_fast_forward,
    })
}

/// Turn a failed `git rebase` invocation into the right typed error.
///
/// Git stops partway for the user, such as at a conflict, and says how to go
/// on. A Git that a signal ended says nothing, so that is a failure of Git, and
/// its error names the way out of a rebase it left in progress.
fn classify_rebase_failure(e: anyhow::Error, is_rebasing: bool, target: &str) -> anyhow::Error {
    let killed = CommandError::find_in(&e).is_some_and(|error| error.signal.is_some());
    // Pull git's stderr from the typed leaf when present so we get the raw
    // conflict-marker bytes regardless of how many `.context(...)` layers wrap
    // the error.
    let detail = e.display_message();
    if is_rebasing && !killed {
        return worktrunk::git::GitError::RebaseConflict {
            target_branch: target.to_string(),
            git_output: detail,
        }
        .into();
    }
    worktrunk::git::GitError::RebaseFailed {
        target_branch: target.to_string(),
        error: detail,
        in_progress: is_rebasing,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::classify_rebase_failure;
    use worktrunk::git::GitError;

    #[test]
    fn conflict_in_rebasing_state_is_a_rebase_conflict() {
        let err = classify_rebase_failure(anyhow::anyhow!("conflict"), true, "main");
        assert!(matches!(
            err.downcast_ref::<GitError>(),
            Some(GitError::RebaseConflict { .. })
        ));
    }

    #[test]
    fn non_rebasing_failure_is_a_rebase_failure() {
        let err = classify_rebase_failure(anyhow::anyhow!("refused"), false, "main");
        assert!(matches!(
            err.downcast_ref::<GitError>(),
            Some(GitError::RebaseFailed { .. })
        ));
    }
}
