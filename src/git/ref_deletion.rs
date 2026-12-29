//! Repository-owned serialization of compare-and-swap branch deletion.
//!
//! Each call runs one `git update-ref -d --no-deref <ref> <original-sha>`, then
//! removes the branch's config, which `git branch -D` would have removed with
//! the ref. A branch can be a symbolic ref to another one, and without
//! `--no-deref` Git would delete the branch it points to.
//! Serialization avoids Worktrunk's own contention on Git's packed-refs and
//! config locks; the original SHA comparison protects commits from concurrent
//! writers. Integration and checkout reads remain outside this coordinator.
//!
//! Git replaces the whole config file to change it, and on Windows a git
//! process that opens the file at that moment fails. `wt step prune` deletes
//! branches while its checks run git, and a failed check aborts it, so it holds
//! a [`DeferredConfigCleanup`] until they finish.
//!
//! A failed deletion returns `false` only when a fresh exact ref read confirms
//! a different live SHA. Missing, unchanged or unreadable refs keep the original
//! Git error, and a failure affects only its caller. Once wt has received a
//! signal that cancels the command, waiting and later calls delete nothing.

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard};

use super::Repository;

#[derive(Debug, Default)]
pub(super) struct RefDeletionCoordinator {
    /// Locked for each whole deletion. Holds the deleted branches whose config
    /// a live [`DeferredConfigCleanup`] will remove, or `None` without one.
    deferred_config: Mutex<Option<Vec<String>>>,
}

impl RefDeletionCoordinator {
    fn lock(&self) -> MutexGuard<'_, Option<Vec<String>>> {
        // Any list of deleted branches is a valid one, so poison is harmless.
        self.deferred_config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Delete iff the original SHA still matches; `false` means a moved live ref.
    pub(super) fn delete(
        &self,
        repo: &Repository,
        branch: &str,
        expected_sha: &str,
    ) -> anyhow::Result<bool> {
        let ref_name = format!("refs/heads/{branch}");
        tracing::debug!(ref_name, "Waiting for safe branch deletion");
        let mut deferred_config = self.lock();
        #[cfg(unix)]
        crate::signal_forwarder::check_cancelled()?;

        let args = ["update-ref", "-d", "--no-deref", &ref_name, expected_sha];
        if let Err(error) = repo.run_command(&args) {
            return match repo.run_command(&["show-ref", "--verify", "--hash", "--", &ref_name]) {
                Ok(live_sha) if live_sha.trim() != expected_sha => Ok(false),
                _ => Err(error),
            };
        }
        match deferred_config.as_mut() {
            Some(branches) => branches.push(branch.to_owned()),
            None => repo.remove_branch_config(branch),
        }
        Ok(true)
    }
}

/// Holds back the config of the branches deleted while it lives, and removes
/// it when dropped. From [`Repository::defer_branch_config_cleanup`].
#[must_use]
pub struct DeferredConfigCleanup<'a>(&'a Repository);

impl Repository {
    /// Leave the config file alone while deleting branches, until the returned
    /// guard drops. The module docs say why.
    pub fn defer_branch_config_cleanup(&self) -> DeferredConfigCleanup<'_> {
        *self.branch_deletions().lock() = Some(Vec::new());
        DeferredConfigCleanup(self)
    }
}

impl Drop for DeferredConfigCleanup<'_> {
    fn drop(&mut self) {
        let mut deferred_config = self.0.branch_deletions().lock();
        let branches: Vec<String> = deferred_config.take().into_iter().flatten().collect();
        if !branches.is_empty()
            && let Ok(output) =
                self.0
                    .run_command(&["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"])
        {
            let live: HashSet<&str> = output.lines().collect();
            for branch in branches {
                if !live.contains(branch.as_str()) {
                    self.0.remove_branch_config(&branch);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::ErrorExt;
    use crate::testing::TestRepo;

    /// A packed ref with an advanced loose override must retain its new commit.
    #[test]
    fn original_sha_preserves_moved_and_missing_refs_and_deletes_unchanged_ref() {
        let test = TestRepo::with_initial_commit();
        for branch in ["moved", "missing", "unchanged"] {
            test.run_git(&["branch", branch]);
        }
        let original = test.git_output(&["rev-parse", "main"]);
        test.run_git(&["pack-refs", "--all"]);
        test.run_git(&["checkout", "moved"]);
        std::fs::write(test.root_path().join("new.txt"), "new work\n").unwrap();
        test.run_git(&["add", "new.txt"]);
        test.run_git(&["commit", "-m", "advance after snapshot"]);
        test.run_git(&["checkout", "main"]);
        let advanced = test.git_output(&["rev-parse", "moved"]);
        assert_ne!(original, advanced);
        test.run_git(&["tag", "refs/heads/missing", &advanced]);
        test.run_git(&["update-ref", "-d", "refs/heads/missing"]);
        let repo = Repository::at(test.root_path()).unwrap();
        let coordinator = repo.branch_deletions();
        assert!(!coordinator.delete(&repo, "moved", &original).unwrap());
        let missing_error = coordinator.delete(&repo, "missing", &original).unwrap_err();
        assert!(super::super::CommandError::find_in(&missing_error).is_some());
        assert!(coordinator.delete(&repo, "unchanged", &original).unwrap());
        assert_eq!(test.git_output(&["rev-parse", "moved"]), advanced);
        assert_eq!(
            test.git_output(&["rev-parse", "refs/tags/refs/heads/missing"]),
            advanced
        );
        for branch in ["missing", "unchanged"] {
            assert!(
                repo.run_command(&[
                    "show-ref",
                    "--verify",
                    "--hash",
                    "--",
                    &format!("refs/heads/{branch}")
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn deleting_an_alias_keeps_the_branch_it_points_to() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&["branch", "target"]);
        test.run_git(&["symbolic-ref", "refs/heads/alias", "refs/heads/target"]);
        let sha = test.git_output(&["rev-parse", "alias"]);
        let repo = Repository::at(test.root_path()).unwrap();

        assert!(
            repo.branch_deletions()
                .delete(&repo, "alias", &sha)
                .unwrap()
        );
        let branches = test.git_output(&["branch", "--format=%(refname:short)"]);
        assert_eq!(branches, "main\ntarget");
    }

    #[test]
    fn deferred_cleanup_leaves_the_config_alone_until_dropped() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&["branch", "feature"]);
        test.run_git(&["config", "branch.feature.remote", "origin"]);
        let sha = test.git_output(&["rev-parse", "feature"]);
        let repo = Repository::at(test.root_path()).unwrap();
        let read_config = || std::fs::read_to_string(repo.git_common_dir().join("config")).unwrap();
        let before = read_config();

        let cleanup = repo.defer_branch_config_cleanup();
        assert!(
            repo.branch_deletions()
                .delete(&repo, "feature", &sha)
                .unwrap()
        );
        assert_eq!(read_config(), before);
        drop(cleanup);
        assert!(!read_config().contains("feature"));
    }

    #[test]
    fn deferred_cleanup_preserves_config_of_recreated_branch() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&["branch", "feature"]);
        let sha = test.git_output(&["rev-parse", "feature"]);
        let repo = Repository::at(test.root_path()).unwrap();

        let cleanup = repo.defer_branch_config_cleanup();
        assert!(
            repo.branch_deletions()
                .delete(&repo, "feature", &sha)
                .unwrap()
        );
        // Recreate the branch (plus a same-name tag so %(refname:short) would
        // disambiguate to "heads/feature") and configure it before cleanup runs.
        test.run_git(&["branch", "feature"]);
        test.run_git(&["tag", "feature"]);
        test.run_git(&["config", "branch.feature.remote", "upstream"]);
        drop(cleanup);

        let config = std::fs::read_to_string(repo.git_common_dir().join("config")).unwrap();
        assert!(config.contains("upstream"));
    }

    #[test]
    fn ref_lock_failures_keep_the_original_error_without_cancelling_other_calls() {
        for packed in [false, true] {
            let test = TestRepo::with_initial_commit();
            for branch in ["blocked", "independent"] {
                test.run_git(&["branch", branch]);
            }
            let lock_name = if packed {
                test.run_git(&["pack-refs", "--all"]);
                test.run_git(&["config", "core.packedRefsTimeout", "0"]);
                "packed-refs.lock"
            } else {
                test.run_git(&["config", "core.filesRefLockTimeout", "0"]);
                "refs/heads/blocked.lock"
            };
            let sha = test.git_output(&["rev-parse", "main"]);
            let repo = Repository::at(test.root_path()).unwrap();
            let lock_path = repo.git_common_dir().join(lock_name);
            std::fs::write(&lock_path, "").unwrap();
            let error = repo
                .branch_deletions()
                .delete(&repo, "blocked", &sha)
                .unwrap_err();
            assert!(error.display_message().contains(lock_name));
            assert!(super::super::CommandError::find_in(&error).is_some());
            assert_eq!(test.git_output(&["rev-parse", "blocked"]), sha);
            std::fs::remove_file(lock_path).unwrap();
            assert!(
                repo.branch_deletions()
                    .delete(&repo, "independent", &sha)
                    .unwrap()
            );
            assert!(
                repo.run_command(&["rev-parse", "--verify", "--quiet", "refs/heads/independent"])
                    .is_err()
            );
        }
    }
}
