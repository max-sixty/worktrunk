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
        self.ensure_clean_for_removal("remove worktree", branch, true)?;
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
    /// Propagates signal kills; degrades other git errors (such as a broken ref
    /// elsewhere in the repo) by still backing up the detached tips.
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
        let count = |tips: &[&str]| -> anyhow::Result<usize> {
            self.run_command(&[&["rev-list", "--count"], tips, &NOT_HELD].concat())?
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
        let start = (!at_head)
            .then(|| self.repo().short_sha(&tips[0]))
            .transpose()?;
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
