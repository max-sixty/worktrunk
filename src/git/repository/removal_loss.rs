//! What removing a worktree would lose besides its uncommitted changes.

use std::collections::HashSet;

use anyhow::Context;

use super::{CommandError, GitError, RefSnapshot, WorkingTree};
use crate::git::path_dir_name;

/// A detached worktree's commits that are on no branch or tag, nor integrated.
#[derive(Debug, Clone)]
pub struct UnreferencedCommits {
    pub count: usize,
    /// The newest of them, one `git log --oneline` line each.
    pub log: String,
    /// Independent tip commits that keeping would hold them all, HEAD first if
    /// it is independent.
    pub tips: Vec<String>,
    /// The first tip, abbreviated, unless it is HEAD.
    pub start: Option<String>,
}

impl UnreferencedCommits {
    /// What the worktree "has", to follow its name in a message.
    pub fn description(&self) -> String {
        let count = self.count;
        let noun = if count == 1 { "commit" } else { "commits" };
        format!("has {count} {noun} on no branch or tag")
    }
}

impl WorkingTree<'_> {
    /// Refuse to remove this worktree, on `branch`, over uncommitted changes or
    /// detached commits that would go with it. `--force` waives this, and
    /// [`stage_worktree_removal`] backs up what it can first.
    ///
    /// [`stage_worktree_removal`]: crate::git::stage_worktree_removal
    pub fn ensure_own_work_kept(&self, branch: Option<&str>) -> anyhow::Result<()> {
        self.ensure_clean("remove worktree", branch, true)?;
        if let Some(commits) = self.unreferenced_commits()? {
            return Err(GitError::UnreferencedCommits {
                name: branch
                    .unwrap_or_else(|| path_dir_name(self.path()))
                    .to_string(),
                path: self.path().to_path_buf(),
                commits: Box::new(commits),
            }
            .into());
        }
        Ok(())
    }

    /// Commits of a detached HEAD that would be lost with this worktree.
    pub(crate) fn unreferenced_commits(&self) -> anyhow::Result<Option<UnreferencedCommits>> {
        let tips = self.detached_tips()?;
        if tips.is_empty() {
            return Ok(None);
        }
        self.unreferenced_among(tips)
    }

    /// Detached tips to back up under `--force`, plus the human-readable reason.
    ///
    /// Propagates signal kills; degrades other git errors (such as a corrupt
    /// object database or unreadable git metadata) by still backing up the
    /// detached tips.
    pub(crate) fn unreferenced_commits_for_force(
        &self,
    ) -> anyhow::Result<Option<(Vec<String>, String)>> {
        let tips = self.detached_tips()?;
        if tips.is_empty() {
            return Ok(None);
        }
        match self.unreferenced_among(tips.clone()) {
            Ok(None) => Ok(None),
            Ok(Some(commits)) => {
                let reason = commits.description();
                Ok(Some((commits.tips, reason)))
            }
            Err(error) if CommandError::find_in(&error).is_some_and(|e| e.signal.is_some()) => {
                Err(error)
            }
            Err(_) => {
                #[cfg(unix)]
                crate::signal_forwarder::check_cancelled()?;
                Ok(Some((
                    tips,
                    "may have commits on no branch or tag".to_string(),
                )))
            }
        }
    }

    fn unreferenced_among(
        &self,
        detached_tips: Vec<String>,
    ) -> anyhow::Result<Option<UnreferencedCommits>> {
        // Some refs don't count as holding a commit. Git keeps the bisect,
        // rewritten and worktree refs per worktree, so they go too. The stash
        // goes when it is popped, and the next backup moves a wt-backup ref on.
        const NOT_HELD: [&str; 7] = [
            "--not",
            "--exclude=refs/bisect/*",
            "--exclude=refs/rewritten/*",
            "--exclude=refs/stash",
            "--exclude=refs/worktree/*",
            "--exclude=refs/wt-backup/*",
            "--glob=refs/*",
        ];
        // `--ignore-missing` skips refs whose target vanished mid-walk (for
        // example, a concurrent `git branch -D` in `wt step prune`'s worker
        // pool unlinking a loose ref between directory scan and object lookup)
        // or dangling refs, instead of aborting with `fatal: bad object`.
        // `detached_tips` already validated every tip in `tips`.
        let count = |tips: &[&str]| -> anyhow::Result<usize> {
            self.run_command(
                &[
                    &["rev-list", "--count", "--ignore-missing"],
                    tips,
                    &NOT_HELD,
                ]
                .concat(),
            )?
            .trim()
            .parse()
            .context("Failed to parse commit count")
        };

        let mut unreferenced = Vec::new();
        for tip in detached_tips {
            if count(&[&tip])? > 0 {
                unreferenced.push(tip);
            }
        }
        if unreferenced.is_empty() {
            return Ok(None);
        }

        let snapshot = self.repo().capture_refs()?;
        let mut tips = Vec::with_capacity(unreferenced.len());
        for tip in unreferenced {
            if !self.is_integrated(&snapshot, &tip)? {
                tips.push(tip);
            }
        }
        if tips.is_empty() {
            return Ok(None);
        }

        // Reduce to independent tips so a bisect midpoint (`HEAD`) does not
        // shadow `BISECT_START` / `refs/bisect/bad` in the recovery hint or
        // overwrite `refs/wt-backup/HEAD` with an older ancestor.
        if tips.len() > 1 {
            let mut args = vec!["merge-base", "--independent"];
            args.extend(tips.iter().map(String::as_str));
            let independent: HashSet<String> = self
                .run_command(&args)?
                .lines()
                .map(str::to_string)
                .collect();
            tips.retain(|tip| independent.contains(tip));
        }

        let refs: Vec<&str> = tips.iter().map(String::as_str).collect();
        let total = count(&refs)?;

        const SHOWN: usize = 10;
        let limit = format!("-{SHOWN}");
        let args = [
            "log",
            "--ignore-missing",
            "--oneline",
            "--no-decorate",
            "--no-show-signature",
            "--color=never",
            &limit,
        ];
        let mut log = self
            .run_command(&[&args, &refs[..], &NOT_HELD].concat())?
            .trim_end()
            .to_string();
        if total > SHOWN {
            log.push_str(&format!("\n… and {} more", total - SHOWN));
        }
        let at_head = self.head_sha()?.as_deref() == Some(tips[0].as_str());
        let start = if at_head {
            None
        } else {
            Some(self.repo().short_sha(&tips[0])?)
        };
        Ok(Some(UnreferencedCommits {
            count: total,
            log,
            start,
            tips,
        }))
    }

    /// The commits this worktree is at while HEAD is detached: HEAD, where a
    /// rebase or bisect in progress began, and per-worktree bisect refs.
    /// Empty on a branch, and for a tip whose commit is missing.
    ///
    /// HEAD itself is asked, not the worktree list: during a rebase that list
    /// names the branch being rebased, which holds none of the new commits.
    fn detached_tips(&self) -> anyhow::Result<Vec<String>> {
        let git_dir = self.git_dir()?;
        // Fast path for files-backend repos: a `HEAD` pointing at a branch
        // (`ref: ...`, other than reftable's `.invalid` stub) is never
        // detached, avoiding a `git symbolic-ref` fork on every `wt remove`.
        if let Ok(head) = std::fs::read_to_string(git_dir.join("HEAD"))
            && let Some(target) = head.trim().strip_prefix("ref: ")
            && target != "refs/heads/.invalid"
        {
            return Ok(Vec::new());
        }
        let sym_args = ["symbolic-ref", "--quiet", "HEAD"];
        let on_branch = self.run_command_output(&sym_args)?;
        match on_branch.status.code() {
            Some(0) => return Ok(Vec::new()),
            Some(1) => {}
            _ => return Err(CommandError::from_failed_output("git", &sym_args, &on_branch).into()),
        }
        let starts: Vec<String> = [
            "rebase-merge/orig-head",
            "rebase-apply/orig-head",
            "BISECT_START",
        ]
        .into_iter()
        .filter_map(|file| std::fs::read_to_string(git_dir.join(file)).ok())
        .map(|start| start.trim().to_string())
        .filter(|start| !start.is_empty())
        .collect();
        // In the order given and without repeats.
        let mut args = vec!["rev-list", "--no-walk=unsorted", "--ignore-missing", "HEAD"];
        args.extend(starts.iter().map(String::as_str));
        args.extend(["--glob=refs/bisect/*", "--"]);
        let tips = self.run_command(&args)?;
        Ok(tips.lines().map(str::to_string).collect())
    }

    /// Whether the default branch has the content of `commit`.
    ///
    /// Propagates signal kills and cancellation; an unresolvable default branch
    /// fails closed ("not integrated").
    fn is_integrated(&self, snapshot: &RefSnapshot, commit: &str) -> anyhow::Result<bool> {
        let Some(default_branch) = self.repo().default_branch() else {
            return Ok(false);
        };
        match self
            .repo()
            .integration_reason(snapshot, commit, &default_branch)
        {
            Ok((_, reason)) => Ok(reason.is_some()),
            Err(error) if CommandError::find_in(&error).is_some_and(|e| e.signal.is_some()) => {
                Err(error)
            }
            Err(_) => {
                #[cfg(unix)]
                crate::signal_forwarder::check_cancelled()?;
                Ok(false)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Repository;
    use crate::testing::TestRepo;

    /// A reftable repo writes `ref: refs/heads/.invalid` to `HEAD`, so
    /// `detached_tips` must fall back to `git symbolic-ref --quiet HEAD`
    /// rather than trusting the files-backend stub.
    #[test]
    fn reftable_repo_uses_symbolic_ref_fallback() {
        let test = TestRepo::with_initial_commit();
        // `git refs migrate` arrived in Git 2.46; older Git (the nightly's
        // 2.43.0 leg) has no way to make a reftable repository.
        let version = test.git_command().arg("--version").run().unwrap();
        let version = String::from_utf8_lossy(&version.stdout);
        let mut parts = version
            .trim()
            .trim_start_matches("git version ")
            .split('.')
            .map(|p| p.parse::<u32>().unwrap_or(0));
        let (major, minor) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
        if (major, minor) < (2, 46) {
            return;
        }
        test.run_git(&["refs", "migrate", "--ref-format=reftable"]);
        let head_stub = std::fs::read_to_string(test.root_path().join(".git/HEAD")).unwrap();
        assert_eq!(head_stub.trim(), "ref: refs/heads/.invalid");

        let repo = Repository::at(test.root_path()).unwrap();
        assert!(
            repo.current_worktree()
                .unreferenced_commits()
                .unwrap()
                .is_none(),
            "attached branch in reftable repo must not be treated as detached"
        );

        test.run_git(&["checkout", "--detach", "HEAD"]);
        std::fs::write(test.root_path().join("orphan.txt"), "work\n").unwrap();
        test.run_git(&["add", "orphan.txt"]);
        test.run_git(&["commit", "-m", "Detached reftable commit"]);
        let repo = Repository::at(test.root_path()).unwrap();
        let commits = repo
            .current_worktree()
            .unreferenced_commits()
            .unwrap()
            .expect("detached commit in reftable repo must be reported");
        assert_eq!(commits.count, 1);
    }

    /// `is_integrated` fails closed (`false`) when `default_branch()` is absent
    /// or points at a ref that no longer resolves, so removal still reports the
    /// detached commits instead of discarding them or aborting with a lookup error.
    #[test]
    fn unreferenced_commits_fails_closed_when_default_branch_is_stale_or_absent() {
        // Stale configured default branch: integration_reason errors, fails closed.
        let stale = TestRepo::with_initial_commit();
        stale.run_git(&["checkout", "--detach", "HEAD"]);
        std::fs::write(stale.root_path().join("wip.txt"), "work\n").unwrap();
        stale.run_git(&["add", "wip.txt"]);
        stale.run_git(&["commit", "-m", "Detached work"]);
        stale.run_git(&["config", "worktrunk.default-branch", "nonexistent"]);

        let repo = Repository::at(stale.root_path()).unwrap();
        let commits = repo
            .current_worktree()
            .unreferenced_commits()
            .unwrap()
            .expect("stale default branch must fail closed and report unreferenced commits");
        assert_eq!(commits.count, 1);

        // Absent default branch (no local branches, no remote): fails closed.
        let absent = TestRepo::with_initial_commit();
        absent.run_git(&["checkout", "--detach", "HEAD"]);
        absent.run_git(&["branch", "-D", "main"]);
        std::fs::write(absent.root_path().join("wip.txt"), "work\n").unwrap();
        absent.run_git(&["add", "wip.txt"]);
        absent.run_git(&["commit", "-m", "Only detached commit"]);

        let repo = Repository::at(absent.root_path()).unwrap();
        assert_eq!(repo.default_branch(), None);
        let commits = repo
            .current_worktree()
            .unreferenced_commits()
            .unwrap()
            .expect("absent default branch must fail closed and report unreferenced commits");
        assert_eq!(commits.count, 2);
    }

    /// `--glob=refs/*` in `unreferenced_among` must skip dangling or
    /// mid-walk-deleted refs rather than aborting with `fatal: bad object`
    /// (which otherwise races with `wt step prune`'s parallel branch deletions).
    #[test]
    fn unreferenced_commits_ignores_missing_refs() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&["checkout", "--detach", "HEAD"]);
        // A dangling ref under `refs/tags/` exercises the same `bad object`
        // path in git's `--glob=refs/*` walk as a branch deleted concurrently
        // by another worker, without breaking `capture_refs()`'s `refs/heads/`
        // `%(committerdate:unix)` lookup on the unreferenced path below.
        std::fs::write(
            test.root_path().join(".git/refs/tags/dangling"),
            format!("{}\n", "1".repeat(40)),
        )
        .unwrap();

        let repo = Repository::at(test.root_path()).unwrap();
        assert!(
            repo.current_worktree()
                .unreferenced_commits()
                .unwrap()
                .is_none(),
            "HEAD on main must still be recognized as held despite a dangling sibling ref"
        );

        std::fs::write(test.root_path().join("wip.txt"), "work\n").unwrap();
        test.run_git(&["add", "wip.txt"]);
        test.run_git(&["commit", "-m", "Detached commit"]);

        let commits = repo
            .current_worktree()
            .unreferenced_commits()
            .unwrap()
            .expect("unreferenced commit must still be reported despite a dangling sibling ref");
        assert_eq!(commits.count, 1);
        assert!(commits.log.contains("Detached commit"), "{}", commits.log);
    }
}
