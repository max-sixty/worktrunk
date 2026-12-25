//! What removing a worktree would lose besides its uncommitted changes.

use anyhow::Context;

use super::{GitError, RefSnapshot, WorkingTree};
use crate::git::path_dir_name;

/// A detached worktree's commits that are on no branch or tag, nor integrated.
#[derive(Debug, Clone)]
pub struct UnreferencedCommits {
    pub count: usize,
    /// The newest of them, one `git log --oneline` line each.
    pub log: String,
    /// The commits that keeping would hold them all, HEAD first if it is one.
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
    /// commits that would go with it. `--force` waives this, and
    /// [`stage_worktree_removal`] backs up what it can first.
    ///
    /// [`stage_worktree_removal`]: crate::git::stage_worktree_removal
    pub fn ensure_own_work_kept(&self, branch: Option<&str>) -> anyhow::Result<()> {
        self.ensure_clean("remove worktree", branch, true)?;
        match self.unreferenced_commits()? {
            Some(commits) => Err(GitError::UnreferencedCommits {
                name: branch
                    .unwrap_or_else(|| path_dir_name(self.path()))
                    .to_string(),
                path: self.path().to_path_buf(),
                commits: Box::new(commits),
            }
            .into()),
            None => Ok(()),
        }
    }

    /// The commits of a detached HEAD that go with this worktree. A branch holds
    /// its own.
    ///
    /// One of [`Self::detached_tips`] has such commits when no ref holds them,
    /// unless their content is in the default branch, the same rule that decides
    /// whether a branch is safe to delete. Commits that only HEAD's reflog still
    /// holds, left behind by an earlier checkout, aren't looked for.
    pub fn unreferenced_commits(&self) -> anyhow::Result<Option<UnreferencedCommits>> {
        self.unreferenced_among(self.detached_tips()?)
    }

    /// [`Self::unreferenced_commits`], for tips the caller has already read.
    pub fn unreferenced_among(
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

        let mut tips = Vec::new();
        for tip in detached_tips {
            let commits = count(&[&tip])?;
            if commits > 0 {
                tips.push((tip, commits));
            }
        }
        if tips.is_empty() {
            return Ok(None);
        }
        let snapshot = self.repo().capture_refs()?;
        tips.retain(|(tip, _)| !self.is_integrated(&snapshot, tip));

        let refs: Vec<&str> = tips.iter().map(|(tip, _)| tip.as_str()).collect();
        let (first, total) = match tips.as_slice() {
            [] => return Ok(None),
            [(tip, commits)] => (tip, *commits),
            [(first, _), ..] => (first, count(&refs)?),
        };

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
        let at_head = self.head_sha()?.as_deref() == Some(first.as_str());
        let start = (!at_head)
            .then(|| self.repo().short_sha(first))
            .transpose()?;
        Ok(Some(UnreferencedCommits {
            count: total,
            log,
            start,
            tips: tips.into_iter().map(|(tip, _)| tip).collect(),
        }))
    }

    /// The commits this worktree is at while HEAD is detached: HEAD, and where a
    /// rebase or bisect in progress began, which it returns to when aborted. A
    /// bisect records only the name of the branch it began on, which can be gone,
    /// so the commit it searches back from counts too.
    /// Empty on a branch, and for a tip whose commit is missing.
    ///
    /// HEAD itself is asked, not the worktree list: during a rebase that list
    /// names the branch being rebased, which holds none of the new commits.
    pub fn detached_tips(&self) -> anyhow::Result<Vec<String>> {
        let on_branch = self.run_command_output(&["symbolic-ref", "--quiet", "HEAD"])?;
        if on_branch.status.success() {
            return Ok(Vec::new());
        }
        let git_dir = self.git_dir()?;
        let starts = [
            "rebase-merge/orig-head",
            "rebase-apply/orig-head",
            "BISECT_START",
        ]
        .into_iter()
        .filter_map(|file| std::fs::read_to_string(git_dir.join(file)).ok())
        .map(|start| start.trim().to_string())
        .chain(["refs/bisect/bad".to_string()]);
        let mut tips: Vec<String> = Vec::new();
        for revision in std::iter::once("HEAD".to_string()).chain(starts) {
            let revision = format!("{revision}^{{commit}}");
            let args = [
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &revision,
            ];
            let output = self.run_command_output(&args)?;
            match output.status.code() {
                Some(0) => {
                    let tip = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if !tips.contains(&tip) {
                        tips.push(tip);
                    }
                }
                // Exit 1: no such ref, or its commit is missing.
                Some(1) => {}
                _ => {
                    return Err(crate::git::CommandError::from_failed_output(
                        "git", &args, &output,
                    )
                    .into());
                }
            }
        }
        Ok(tips)
    }

    /// Whether the default branch has the content of `commit`. No verdict, as
    /// when the default branch is gone, reads as no.
    fn is_integrated(&self, snapshot: &RefSnapshot, commit: &str) -> bool {
        self.repo().default_branch().is_some_and(|default_branch| {
            matches!(
                self.repo()
                    .integration_reason(snapshot, commit, &default_branch),
                Ok((_, Some(_)))
            )
        })
    }
}
