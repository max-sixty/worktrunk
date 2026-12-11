//! Repository-owned serialization of compare-and-swap branch deletion.
//!
//! Each call runs one `git update-ref -d <ref> <original-sha>`. Serialization
//! avoids Worktrunk's own contention on Git's packed-refs lock; the original
//! SHA comparison protects commits from concurrent writers. Integration and
//! checkout reads remain outside this coordinator.
//!
//! A failed deletion returns `false` only when a fresh exact ref read confirms
//! a different live SHA. Missing, unchanged or unreadable refs keep the original
//! Git error, and a failure affects only its caller. Once wt has received a
//! signal that cancels the command, waiting and later calls delete nothing.

use std::sync::Mutex;

use super::Repository;

#[derive(Debug, Default)]
pub(super) struct RefDeletionCoordinator {
    serialized: Mutex<()>,
}

impl RefDeletionCoordinator {
    /// Delete iff the original SHA still matches; `false` means a moved live ref.
    pub(super) fn delete(
        &self,
        repo: &Repository,
        ref_name: &str,
        expected_sha: &str,
    ) -> anyhow::Result<bool> {
        tracing::debug!(ref_name, "Waiting for safe branch deletion");
        // The guard protects (), so poison cannot corrupt shared data.
        let _serialized = self.serialized.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(unix)]
        if let Some(signal) = crate::signal_forwarder::operation_interrupt_signal() {
            return Err(super::WorktrunkError::Interrupted { signal }.into());
        }

        repo.run_command(&["update-ref", "-d", ref_name, expected_sha])
            .map(|_| true)
            .or_else(|error| {
                match repo.run_command(&["show-ref", "--verify", "--hash", "--", ref_name]) {
                    Ok(live_sha) if live_sha.trim() != expected_sha => Ok(false),
                    _ => Err(error),
                }
            })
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
        assert!(
            !coordinator
                .delete(&repo, "refs/heads/moved", &original)
                .unwrap()
        );
        let missing_error = coordinator
            .delete(&repo, "refs/heads/missing", &original)
            .unwrap_err();
        assert!(super::super::CommandError::find_in(&missing_error).is_some());
        assert!(
            coordinator
                .delete(&repo, "refs/heads/unchanged", &original)
                .unwrap()
        );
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
                .delete(&repo, "refs/heads/blocked", &sha)
                .unwrap_err();
            assert!(error.display_message().contains(lock_name));
            assert!(super::super::CommandError::find_in(&error).is_some());
            assert_eq!(test.git_output(&["rev-parse", "blocked"]), sha);
            std::fs::remove_file(lock_path).unwrap();
            assert!(
                repo.branch_deletions()
                    .delete(&repo, "refs/heads/independent", &sha)
                    .unwrap()
            );
            assert!(
                repo.run_command(&["rev-parse", "--verify", "--quiet", "refs/heads/independent"])
                    .is_err()
            );
        }
    }
}
