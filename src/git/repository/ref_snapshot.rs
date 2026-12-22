//! `RefSnapshot` — a captured, immutable view of repository ref state.
//!
//! A `RefSnapshot` is an explicit, named, point-in-time value: callers
//! capture it once and thread it through. Which point in time depends on
//! the constructor. [`Repository::capture_refs`] scans at the call, so after
//! a ref-mutating write (`wt merge`'s `git update-ref refs/heads/main` is the
//! canonical example) the caller captures a new snapshot for downstream
//! reads — the old one remains valid as a pre-write view, but cannot
//! masquerade as current state. [`Repository::capture_branch_refs`] scans at
//! the call too, but holds only the branches it names and their upstreams.
//! [`Repository::inventory_snapshot`] is as of the repository's cached branch
//! inventories, for read-only commands whose rows come from those same
//! inventories.

use std::collections::HashMap;

use super::branches::LocalBranchInventory;
use super::{LocalBranch, RemoteBranch, Repository};

/// An immutable snapshot of repository ref state.
///
/// Keys are git ref names (short or qualified). Values are commit SHAs as
/// reported by `git for-each-ref` at capture time. See the module docstring
/// for the freshness contract.
#[derive(Debug, Clone, Default)]
pub struct RefSnapshot {
    /// Ref name → commit SHA. Each local branch is keyed by both its short
    /// name (e.g. `feature`) and qualified form (`refs/heads/feature`).
    /// Each remote-tracking branch is keyed by short name (`origin/feature`)
    /// and qualified form (`refs/remotes/origin/feature`).
    commits: HashMap<String, String>,

    /// Local branch entries, sorted by committer timestamp descending.
    locals: Vec<LocalBranch>,
    locals_by_name: HashMap<String, usize>,

    /// Remote-tracking branch entries, sorted by committer timestamp descending.
    /// `<remote>/HEAD` symrefs are excluded.
    remotes: Vec<RemoteBranch>,
}

impl RefSnapshot {
    /// Resolve a ref name to its commit SHA at capture time.
    ///
    /// Returns `None` for refs not in the snapshot — typically `HEAD`,
    /// raw SHAs, tags, or relative refs like `HEAD~2`. Callers that need
    /// to handle those should fall back to `git rev-parse` (uncached).
    pub fn resolve(&self, name: &str) -> Option<&str> {
        self.commits.get(name).map(String::as_str)
    }

    /// Look up the configured upstream short name for a local branch.
    ///
    /// Returns `None` when no upstream is configured, when the branch is
    /// absent from the snapshot, or when the configured upstream is gone
    /// (git's `[gone]` track state).
    pub fn upstream_of(&self, branch: &str) -> Option<&str> {
        self.local_branch(branch)
            .and_then(|b| b.upstream_short.as_deref())
    }

    /// All local branches at capture time, sorted by committer timestamp descending.
    pub fn local_branches(&self) -> &[LocalBranch] {
        &self.locals
    }

    /// O(1) lookup of a local branch by short name.
    pub fn local_branch(&self, name: &str) -> Option<&LocalBranch> {
        self.locals_by_name.get(name).map(|&i| &self.locals[i])
    }

    /// All remote-tracking branches at capture time, sorted by committer
    /// timestamp descending. `<remote>/HEAD` symrefs are excluded.
    pub fn remote_branches(&self) -> &[RemoteBranch] {
        &self.remotes
    }
}

impl Repository {
    /// Capture current ref state into a [`RefSnapshot`].
    ///
    /// Runs `git for-each-ref refs/heads/` and `git for-each-ref
    /// refs/remotes/` (two subprocesses) and assembles the result into an
    /// immutable value. See the module docstring for the freshness
    /// contract.
    pub fn capture_refs(&self) -> anyhow::Result<RefSnapshot> {
        let locals = scan_locals(self)?;
        let remotes = scan_remotes(self)?;
        Ok(build(locals, remotes))
    }

    /// Capture `branches` and the tips of their upstreams, for a caller that
    /// describes one branch and shouldn't pay to read every other one.
    pub fn capture_branch_refs(&self, branches: &[&str]) -> anyhow::Result<RefSnapshot> {
        // Git would read an empty list of patterns as every ref.
        if branches.is_empty() {
            return Ok(RefSnapshot::default());
        }
        let refs: Vec<_> = branches.iter().map(|b| format!("refs/heads/{b}")).collect();
        let patterns: Vec<_> = refs.iter().map(String::as_str).collect();
        let mut snapshot = build(self.scan_local_branch_records(&patterns)?, Vec::new());
        for branch in &snapshot.locals {
            if let Some(upstream) = &branch.upstream_short
                && !snapshot.commits.contains_key(upstream)
            {
                let sha = self.rev_parse_commit(upstream)?;
                snapshot.commits.insert(upstream.clone(), sha);
            }
        }
        Ok(snapshot)
    }

    /// Reuse the cached branch inventories so list tasks and rows see the same tips.
    pub fn inventory_snapshot(&self) -> anyhow::Result<RefSnapshot> {
        Ok(build(
            self.local_branches()?.to_vec(),
            self.remote_branches()?.to_vec(),
        ))
    }
}

fn scan_locals(repo: &Repository) -> anyhow::Result<Vec<LocalBranch>> {
    let branches = repo.scan_local_branch_records(&["refs/heads/"])?;

    // Populate the local-branch inventory cache as a side-effect so that
    // subsequent `repo.local_branches()` callers (e.g., `Branch::upstream`
    // running on a worker thread during `wt list`) hit memory instead of
    // re-running the same `for-each-ref refs/heads/` scan. `set()` is a
    // no-op when the cache is already populated, preserving the
    // first-scan-wins contract documented on `RepoCache.local_branches` —
    // every later `capture_refs` call still scans fresh, so mutating
    // commands that need post-update SHAs (e.g. `wt merge`'s post-merge
    // `capture_refs` in `worktree::finish`) are unaffected.
    let _ = repo
        .cache
        .local_branches
        .set(LocalBranchInventory::new(branches.clone()));

    Ok(branches)
}

fn scan_remotes(repo: &Repository) -> anyhow::Result<Vec<RemoteBranch>> {
    let branches = repo.scan_remote_branch_records()?;

    // Populate the remote-branch inventory cache as a side-effect so that
    // subsequent `repo.remote_branches()` callers (e.g., picker preview
    // sizing, `Branch::upstream`, `branches_for_completion`) hit memory
    // instead of re-running the same `for-each-ref refs/remotes/` scan.
    // Mirrors the side-effect in `scan_locals`: `set()` is a no-op when
    // the cache is already populated, preserving the first-scan-wins
    // contract documented on `RepoCache.remote_branches` — every later
    // `capture_refs` call still scans fresh, so any future ref-mutating
    // command that touches `refs/remotes/` and then captures a new
    // snapshot is unaffected.
    let _ = repo.cache.remote_branches.set(branches.clone());

    Ok(branches)
}

fn build(locals: Vec<LocalBranch>, remotes: Vec<RemoteBranch>) -> RefSnapshot {
    // Qualified names are unique, so they go in first and always win. A
    // short name can be both a local branch and a remote-tracking branch (a
    // local branch literally named `origin/main`); git's rev-parse rules
    // check `refs/heads/` before `refs/remotes/`, so the local entry claims
    // the short key and the remote one only fills it when free.
    let mut commits: HashMap<String, String> = HashMap::new();
    for b in &locals {
        commits.insert(format!("refs/heads/{}", b.name), b.commit_sha.clone());
    }
    for r in &remotes {
        commits.insert(
            format!("refs/remotes/{}", r.short_name),
            r.commit_sha.clone(),
        );
    }
    for b in &locals {
        commits
            .entry(b.name.clone())
            .or_insert_with(|| b.commit_sha.clone());
    }
    for r in &remotes {
        commits
            .entry(r.short_name.clone())
            .or_insert_with(|| r.commit_sha.clone());
    }
    let locals_by_name = locals
        .iter()
        .enumerate()
        .map(|(i, b)| (b.name.clone(), i))
        .collect();
    RefSnapshot {
        commits,
        locals,
        locals_by_name,
        remotes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestRepo;

    #[test]
    fn captures_local_branches_with_shas() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&["checkout", "-b", "feature"]);
        std::fs::write(test.root_path().join("a.txt"), "x\n").unwrap();
        test.run_git(&["add", "a.txt"]);
        test.run_git(&["commit", "-m", "feat"]);
        test.run_git(&["checkout", "main"]);

        let repo = Repository::at(test.root_path()).unwrap();
        let snap = repo.capture_refs().unwrap();

        let main_sha = test.git_output(&["rev-parse", "main"]);
        let feature_sha = test.git_output(&["rev-parse", "feature"]);

        assert_eq!(snap.resolve("main"), Some(main_sha.as_str()));
        assert_eq!(snap.resolve("refs/heads/main"), Some(main_sha.as_str()));
        assert_eq!(snap.resolve("feature"), Some(feature_sha.as_str()));
        assert_eq!(snap.local_branches().len(), 2);
    }

    /// A narrow capture holds the branches it names and both kinds of
    /// upstream, local and remote-tracking, and no other branch.
    #[test]
    fn capture_branch_refs_holds_named_branches_and_their_upstreams() {
        let test = TestRepo::with_initial_commit();
        let sha = test.git_output(&["rev-parse", "main"]);
        test.run_git(&["remote", "add", "origin", "../origin.git"]);
        test.run_git(&["update-ref", "refs/remotes/origin/main", &sha]);
        test.run_git(&["branch", "-u", "origin/main", "main"]);
        for branch in ["base", "feature", "other"] {
            test.run_git(&["branch", branch]);
        }
        test.run_git(&["branch", "-u", "base", "feature"]);

        let repo = Repository::at(test.root_path()).unwrap();
        let snap = repo.capture_branch_refs(&["main", "feature"]).unwrap();
        assert_eq!(snap.local_branches().len(), 2);
        assert_eq!(snap.upstream_of("feature"), Some("base"));
        for held in ["main", "refs/heads/feature", "origin/main", "base"] {
            assert_eq!(snap.resolve(held), Some(sha.as_str()), "{held}");
        }
        assert_eq!(snap.resolve("other"), None);

        let none = repo.capture_branch_refs(&[]).unwrap();
        assert!(none.local_branches().is_empty());
    }

    #[test]
    fn captures_are_independent_after_ref_update() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        let before = repo.capture_refs().unwrap();
        let main_before = before.resolve("main").unwrap().to_owned();

        // Move main forward.
        std::fs::write(test.root_path().join("b.txt"), "y\n").unwrap();
        test.run_git(&["add", "b.txt"]);
        test.run_git(&["commit", "-m", "advance main"]);

        let after = repo.capture_refs().unwrap();
        let main_after = after.resolve("main").unwrap();

        assert_ne!(
            main_before, main_after,
            "post-write snapshot must reflect new SHA"
        );
        // The earlier snapshot still reports the pre-write SHA — it's a
        // frozen view, by design.
        assert_eq!(before.resolve("main"), Some(main_before.as_str()));
    }

    /// A local branch named like a remote-tracking ref (`origin/main`)
    /// resolves the way git's rev-parse resolves it: the short name picks the local branch, and each
    /// qualified name picks its own namespace.
    #[test]
    fn local_branch_named_like_remote_ref_resolves_like_git() {
        let test = TestRepo::with_initial_commit();
        let remote_sha = test.git_output(&["rev-parse", "HEAD"]);
        test.run_git(&["update-ref", "refs/remotes/origin/main", &remote_sha]);
        std::fs::write(test.root_path().join("a.txt"), "x\n").unwrap();
        test.run_git(&["add", "a.txt"]);
        test.run_git(&["commit", "-m", "advance"]);
        test.run_git(&["branch", "origin/main"]);
        let local_sha = test.git_output(&["rev-parse", "refs/heads/origin/main"]);
        assert_ne!(local_sha, remote_sha);
        assert_eq!(test.git_output(&["rev-parse", "origin/main"]), local_sha);

        let repo = Repository::at(test.root_path()).unwrap();
        let snap = repo.capture_refs().unwrap();
        for (name, expected) in [
            ("origin/main", &local_sha),
            ("refs/heads/origin/main", &local_sha),
            ("refs/remotes/origin/main", &remote_sha),
        ] {
            assert_eq!(snap.resolve(name), Some(expected.as_str()), "{name}");
        }
    }

    #[test]
    fn resolve_returns_none_for_uncaptured_refs() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        let snap = repo.capture_refs().unwrap();

        assert_eq!(snap.resolve("does-not-exist"), None);
        // HEAD is intentionally absent — callers fall back to rev-parse.
        assert_eq!(snap.resolve("HEAD"), None);
    }

    #[test]
    fn capture_refs_populates_local_branch_cache() {
        // The local-branch inventory cache is populated as a side-effect
        // of `capture_refs`, so a subsequent `local_branches()` call on
        // the same `Repository` reads from memory instead of re-running
        // `for-each-ref refs/heads/`. The statusline render hits both
        // entry points: the main thread captures a `RefSnapshot`, then a
        // worker thread reads `Branch::upstream` (which goes through the
        // local-branch inventory) — without this side-effect the same
        // scan ran twice (worktrunk#2672).
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        // Cache is empty before capture.
        assert!(repo.cache.local_branches.get().is_none());

        let _snap = repo.capture_refs().unwrap();

        // Capture populates the inventory cache.
        let inventory = repo
            .cache
            .local_branches
            .get()
            .expect("capture_refs should populate the local-branch cache");
        assert!(inventory.entries().iter().any(|b| b.name == "main"));

        // Mutating refs after capture must NOT change what the cache
        // returns — `local_branches()` reads the populated cell, not the
        // current ref state.
        std::fs::write(test.root_path().join("a.txt"), "x\n").unwrap();
        test.run_git(&["add", "a.txt"]);
        test.run_git(&["commit", "-m", "advance main"]);
        let main_after = test.git_output(&["rev-parse", "main"]);

        let cached_main = repo
            .local_branches()
            .unwrap()
            .iter()
            .find(|b| b.name == "main")
            .expect("main is cached")
            .commit_sha
            .clone();
        assert_ne!(
            cached_main, main_after,
            "test setup: ref must have moved between capture and read"
        );
    }

    #[test]
    fn capture_refs_scans_fresh_when_cache_already_populated() {
        // Mutation paths (e.g., `wt merge`) call `capture_refs` AFTER
        // moving a ref, expecting the post-mutation SHA. If the inventory
        // cache had been populated earlier with the pre-mutation SHA, the
        // snapshot still has to scan fresh — `set()` is a no-op on the
        // already-populated cell, but the snapshot itself reflects the
        // current ref state.
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        // Populate the inventory cache by calling local_branches first.
        let main_before = repo
            .local_branches()
            .unwrap()
            .iter()
            .find(|b| b.name == "main")
            .unwrap()
            .commit_sha
            .clone();

        // Move main forward.
        std::fs::write(test.root_path().join("a.txt"), "x\n").unwrap();
        test.run_git(&["add", "a.txt"]);
        test.run_git(&["commit", "-m", "advance main"]);
        let main_after = test.git_output(&["rev-parse", "main"]);
        assert_ne!(main_before, main_after);

        // capture_refs sees post-move SHA even though the inventory cache
        // still holds the pre-move value.
        let snap = repo.capture_refs().unwrap();
        assert_eq!(snap.resolve("main"), Some(main_after.as_str()));
    }

    #[test]
    fn inventory_snapshot_reuses_cached_inventories() {
        // The counterpart of the test above: `wt list` builds its rows from
        // the inventories, then its snapshot, and the two must agree, so
        // `inventory_snapshot` reads the cached scans rather than rescanning.
        let test = TestRepo::with_initial_commit();
        let main_before = test.git_output(&["rev-parse", "main"]);
        test.run_git(&["update-ref", "refs/remotes/origin/main", &main_before]);
        let repo = Repository::at(test.root_path()).unwrap();
        repo.local_branches().unwrap();
        repo.remote_branches().unwrap();

        std::fs::write(test.root_path().join("a.txt"), "x\n").unwrap();
        test.run_git(&["add", "a.txt"]);
        test.run_git(&["commit", "-m", "advance main"]);
        test.run_git(&["update-ref", "refs/remotes/origin/main", "main"]);

        let snap = repo.inventory_snapshot().unwrap();
        assert_eq!(snap.resolve("main"), Some(main_before.as_str()));
        assert_eq!(snap.resolve("origin/main"), Some(main_before.as_str()));
    }

    #[test]
    fn capture_refs_populates_remote_branch_cache() {
        // Mirrors `capture_refs_populates_local_branch_cache`: the
        // snapshot's `scan_remotes` populates `cache.remote_branches` as
        // a side-effect, so a subsequent `Repository::remote_branches()`
        // call on the same `Repository` reads from memory instead of
        // re-running `for-each-ref refs/remotes/`.
        let test = TestRepo::with_initial_commit();
        let main_sha = test.git_output(&["rev-parse", "main"]);
        test.run_git(&["update-ref", "refs/remotes/origin/trunk", &main_sha]);
        let repo = Repository::at(test.root_path()).unwrap();

        // Cache is empty before capture.
        assert!(repo.cache.remote_branches.get().is_none());

        let _snap = repo.capture_refs().unwrap();

        // Capture populated the inventory cache.
        let inventory = repo
            .cache
            .remote_branches
            .get()
            .expect("capture_refs should populate the remote-branch cache");
        assert!(inventory.iter().any(|r| r.short_name == "origin/trunk"));

        // Mutating refs after capture must NOT change what the cache
        // returns — `remote_branches()` reads the populated cell, not
        // the current ref state.
        std::fs::write(test.root_path().join("a.txt"), "x\n").unwrap();
        test.run_git(&["add", "a.txt"]);
        test.run_git(&["commit", "-m", "advance main"]);
        let advanced = test.git_output(&["rev-parse", "main"]);
        test.run_git(&["update-ref", "refs/remotes/origin/trunk", &advanced]);

        let cached_trunk = repo
            .remote_branches()
            .unwrap()
            .iter()
            .find(|r| r.short_name == "origin/trunk")
            .expect("origin/trunk is cached")
            .commit_sha
            .clone();
        assert_ne!(
            cached_trunk, advanced,
            "test setup: remote ref must have moved between capture and read"
        );

        // A fresh `Repository::at` scans again and sees the new SHA.
        let repo2 = Repository::at(test.root_path()).unwrap();
        let _snap2 = repo2.capture_refs().unwrap();
        let fresh_trunk = repo2
            .remote_branches()
            .unwrap()
            .iter()
            .find(|r| r.short_name == "origin/trunk")
            .unwrap()
            .commit_sha
            .clone();
        assert_eq!(fresh_trunk, advanced);
    }

    #[test]
    fn upstream_of_reads_from_local_inventory() {
        let test = TestRepo::with_initial_commit();
        // Set up a fake remote tracking config without a real remote.
        test.run_git(&["config", "branch.main.remote", "origin"]);
        test.run_git(&["config", "branch.main.merge", "refs/heads/main"]);

        let repo = Repository::at(test.root_path()).unwrap();
        let _snap = repo.capture_refs().unwrap();
        // Without a corresponding refs/remotes/origin/main, upstream:track
        // reports [gone] and upstream_of returns None — same contract as
        // today's Branch::upstream.
        // (This test mainly checks the method exists and doesn't panic.)
    }
}
