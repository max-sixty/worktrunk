//! Integration detection operations for Repository.
//!
//! Methods for determining if a branch has been integrated into the target
//! (same commit, ancestor, trees match, etc.).

use std::collections::HashMap;

use anyhow::{Context, bail};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::{RefSnapshot, Repository};
use crate::git::merge_tree_probe::{self, MergeTreeOutcome};
use crate::git::{IntegrationReason, PlumbingDiff, check_integration, compute_integration_lazy};
use crate::shell_exec::Cmd;

/// Integration targets for `wt list`'s status column.
///
/// In the diverged case (local and upstream both have unique commits), the
/// safety path ORs over both — so the column needs to consider both, too.
/// Every other case collapses to a single target. See
/// [`Repository::integration_targets`] for the resolution rules.
#[derive(Debug, Clone)]
pub struct IntegrationTargets {
    /// Primary target — the only ref to check unless `secondary` is set.
    pub primary: String,
    /// Secondary target, only set in the diverged case.
    pub secondary: Option<String>,
}

/// Select the comparison-base name from resolved integration targets: the
/// primary target ([`IntegrationTargets::primary`]), falling back to the raw
/// default branch name when targets couldn't be resolved (snapshot capture
/// failed / no upstream relationship known).
///
/// The single home for the "primary-else-default" rule shared by the `wt list`
/// comparison columns (the list collector's `comparison_base`) and the
/// diff/summary preview panes ([`Repository::branch_diff_spec`]) — so the
/// dimmed column number and the pane can't drift onto different bases.
pub fn select_comparison_base<'a>(
    targets: Option<&'a IntegrationTargets>,
    default_branch: Option<&'a str>,
) -> Option<&'a str> {
    targets.map(|t| t.primary.as_str()).or(default_branch)
}

/// Git's well-known empty-tree object in a SHA-1 repository. Diffing a commit
/// against it yields the commit's full content as additions — the
/// orphan-branch fallback for the diff/summary preview panes, and the staged
/// diff's base on an unborn branch. [`Repository::empty_tree_sha`] picks the
/// id for the repository's object format.
pub(super) const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The empty-tree object in a SHA-256 repository.
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

/// The upstream-aware base a branch's content is measured against in the
/// diff/summary preview panes — [`IntegrationTargets::primary`], resolved once
/// per repo. Carries both the display name (for "no file changes vs X"
/// messages) and its resolved SHA (for disk-cache keying).
#[derive(Debug, Clone)]
pub(in crate::git) struct ComparisonBase {
    /// Display name of the base (e.g. `main`, or `origin/main` when the local
    /// default lags its upstream).
    pub name: String,
    /// The base's resolved commit SHA. `resolve_comparison_base` returns `None`
    /// rather than a base whose SHA won't resolve, so this is always present.
    pub sha: String,
}

/// How a branch's content is diffed against the mainline for the diff and
/// summary preview panes.
///
/// The base is the **upstream-aware comparison base** — the same ref the
/// ahead/behind and branch-diff columns measure against — so a stale fork
/// default can't make the panes describe upstream commits as the
/// branch's own changes. Orphan branches (no merge base with the base) fall
/// back to a full diff against the empty tree, so a root-style branch shows its
/// content instead of "no file changes". Built by
/// [`Repository::branch_diff_spec`].
#[derive(Debug, Clone)]
pub struct BranchDiffSpec {
    /// The tree-ish the branch's changes are measured from, for both the
    /// committed diff (to the branch head) and the unified diff (to the
    /// worktree): the merge-base SHA normally, or the empty tree for an
    /// orphan. `None` when merge-base resolution failed, so the panes report
    /// the diff as unavailable rather than guess a base.
    pub diff_base: Option<String>,
    /// Display name of the comparison base, for "no file changes vs X".
    pub base_name: String,
    /// Stable SHA identifying the base for disk-cache keying: the base's commit
    /// SHA, or the empty-tree SHA for an orphan.
    pub cache_sha: String,
}

/// Result of the combined merge-tree + patch-id integration probe.
///
/// Encapsulates the two-step sequence: first try `merge-tree --write-tree` to
/// check if merging would add anything, then fall back to patch-id matching
/// when merge-tree conflicts. A clean merge that adds nothing is confirmed
/// without merge drivers, and that confirmation can also conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeProbeResult {
    /// Whether merging the branch into target would change the target's tree.
    /// Always `true` when merge-tree conflicts (conservative).
    pub would_merge_add: bool,
    /// Whether patch-id matching found the branch's changes on target — either
    /// as a single squash-merge commit or commit by commit (rebase merge).
    /// Only `true` when merge-tree conflicted AND patch-id found a match.
    pub is_patch_id_match: bool,
}

/// How many commits the patch-id fallback is willing to walk on the target
/// side before giving up.
///
/// [`Repository::is_merged_via_patch_id`] walks
/// `{merge-base}..{target}` and diffs each uncached commit through
/// `git diff-tree --stdin -p | git patch-id`. That range is unbounded:
/// on a fast-moving repo an old branch can sit tens of thousands of commits
/// behind the tip, and a single such check then dominates `wt list`,
/// `wt remove`, and `wt step prune` (the latter goes visibly silent waiting
/// for it). A bounded `git rev-list --max-count=501` enforces this cap.
///
/// `500` is conservative because count is only a rough proxy for cost — the
/// per-commit work scales with `changed_files × changed_lines`, and a
/// multi-commit branch can append up to as many commits of its own to the same
/// pipe (worst case ~2× the diff work). Working back from "keep one check
/// under a few seconds" on a heavy monorepo (~50-100 KB patches), 500 holds.
/// On a typical repo (~5-20 KB patches), 500 is well under a second. Branches
/// merged within a normal review-and-cleanup cycle sit well inside this.
///
/// # Limitation
///
/// A branch that was squash- or rebase-merged but whose merge point now sits
/// more than `PATCH_ID_SCAN_MAX_COMMITS` commits behind the default-branch tip
/// is reported as *not* integrated. This is the safe direction — the branch is
/// kept rather than wrongly deleted — and `wt remove -D` still removes it. The
/// fallback also only runs when `git merge-tree` itself conflicts (the same
/// files were modified again after the merge), so the affected set is already
/// narrow. There is no config knob; bump this constant if the trade-off needs
/// tuning.
const PATCH_ID_SCAN_MAX_COMMITS: usize = 500;

/// Whether each of `branch_commits` has a distinct commit in `target_commits`
/// with the same patch-id, looked up in `patch_ids`.
///
/// The match is a multiset: each target commit vouches for one branch commit,
/// so a branch that repeats a patch needs the target to repeat it too. A
/// branch commit without a patch-id has no twin: an empty commit, or a merge,
/// whose conflict resolution could hold content that no patch-id covers.
fn every_commit_has_twin(
    patch_ids: &IndexMap<String, Option<String>>,
    branch_commits: &[&str],
    target_commits: &[&str],
) -> bool {
    let patch_id = |sha: &&str| patch_ids.get(*sha).and_then(Option::as_deref);
    let mut unclaimed: HashMap<&str, usize> = HashMap::new();
    for pid in target_commits.iter().filter_map(patch_id) {
        *unclaimed.entry(pid).or_default() += 1;
    }
    branch_commits.iter().all(|sha| {
        patch_id(sha)
            .and_then(|pid| unclaimed.get_mut(pid))
            .filter(|count| **count > 0)
            .map(|count| *count -= 1)
            .is_some()
    })
}

impl Repository {
    /// Check if `base_sha` is an ancestor of `head_sha`, taking commit SHAs
    /// directly. Derived from [`Self::merge_base_by_sha`] (`merge_base ==
    /// Some(base_sha)`), reusing its in-memory and persistent cache instead of
    /// spawning a separate `git merge-base --is-ancestor` subprocess.
    ///
    /// Callers that hold SHAs (e.g., from a `RefSnapshot` or a
    /// `BranchRef.commit_sha`) should prefer this form.
    pub fn is_ancestor_by_sha(&self, base_sha: &str, head_sha: &str) -> anyhow::Result<bool> {
        Ok(self.merge_base_by_sha(base_sha, head_sha)?.as_deref() == Some(base_sha))
    }

    /// Check if a branch has file changes beyond the merge-base with target.
    ///
    /// Uses merge-base (cached) to find common ancestor, then two-dot diff to
    /// check for file changes. Returns false when the diff is empty (no added changes).
    ///
    /// For orphan branches (no common ancestor with target), returns true since all
    /// their changes are unique.
    ///
    /// Takes commit SHAs, so callers holding SHAs from a [`RefSnapshot`] (or
    /// `BranchRef.commit_sha`) go straight to the persistent SHA-keyed cache
    /// without resolving ref names.
    pub fn has_added_changes_by_sha(
        &self,
        branch_sha: &str,
        target_sha: &str,
    ) -> anyhow::Result<bool> {
        // Orphan branches have no common ancestor, so all their changes are unique.
        let Some(merge_base) = self.merge_base_by_sha(target_sha, branch_sha)? else {
            return Ok(true);
        };

        // An ancestor (or identical commit) has an empty diff from merge-base to itself.
        if merge_base == branch_sha {
            return Ok(false);
        }

        // Key the disk cache by `(branch_sha, merge_base)` rather than
        // `(branch_sha, target_sha)`: `diff-tree --quiet merge_base branch`
        // depends only on those two SHAs, so advancing `target_sha` keeps
        // hitting the cached result whenever `merge_base` is unchanged.
        if let Some(cached) = super::sha_cache::has_added_changes(self, branch_sha, &merge_base) {
            return Ok(cached);
        }

        let args = PlumbingDiff::Tree.args(&["--quiet", &merge_base, branch_sha, "--"]);
        let output = self.run_command_output(&args)?;
        let result = match output.status.code() {
            Some(0) => false,
            Some(1) => true,
            _ => {
                return Err(
                    crate::git::CommandError::from_failed_output("git", &args, &output).into(),
                );
            }
        };
        super::sha_cache::put_has_added_changes(self, branch_sha, &merge_base, result);
        Ok(result)
    }

    /// Check if two commits have identical tree content (same files/directories).
    /// Returns true when content is identical even if commit history differs.
    ///
    /// Useful for detecting squash merges or rebases where the content has been
    /// integrated but commit ancestry doesn't show the relationship.
    ///
    /// Both commit→tree resolutions go through `commit_to_tree_sha`, so the
    /// shared target side (the default-branch tip, identical across every
    /// `wt list` row) is peeled once per process and shared with
    /// `would_merge_add_to_target`'s lookup. Inputs are commit SHAs, so the
    /// mapping is content-addressed and immune to ref-name staleness.
    pub fn trees_match_by_sha(&self, commit_sha1: &str, commit_sha2: &str) -> anyhow::Result<bool> {
        Ok(self.commit_to_tree_sha(commit_sha1)? == self.commit_to_tree_sha(commit_sha2)?)
    }

    /// Check if merging `head_sha` into `base_sha` would result in conflicts.
    ///
    /// Uses `git merge-tree` to simulate a merge without touching the working tree.
    /// Returns true if conflicts would occur, false for a clean merge.
    pub fn has_merge_conflicts_by_sha(
        &self,
        base_sha: &str,
        head_sha: &str,
    ) -> anyhow::Result<bool> {
        // Unrelated histories (no common ancestor) can't be merged — that's a conflict.
        let Some(merge_base) = self.merge_base_by_sha(base_sha, head_sha)? else {
            return Ok(true);
        };
        // Already an ancestor of base (no-op merge) or pure fast-forward (base
        // is an ancestor of head): neither side diverged, so three-way merge
        // never conflicts.
        if merge_base == head_sha || merge_base == base_sha {
            return Ok(false);
        }
        Ok(matches!(
            self.merge_tree_outcome(base_sha, head_sha)?,
            MergeTreeOutcome::Conflict
        ))
    }

    /// Check merge conflicts for a working tree represented by a tree SHA.
    ///
    /// Unlike [`Self::has_merge_conflicts_by_sha`] which takes commit SHAs,
    /// this accepts a raw tree SHA (from `git write-tree`) and the branch HEAD
    /// commit SHA. On cache miss, creates an ephemeral commit via
    /// `git commit-tree` to feed `merge-tree` (which requires commit objects
    /// for merge-base resolution). On cache hit, no commit is created.
    ///
    /// The cache key is `(base_commit_sha, branch_head_sha+tree_sha)` — a
    /// composite that captures all three inputs to the three-way merge:
    /// the base tree, the merge-base (via branch HEAD ancestry), and the
    /// working tree content.
    pub fn has_merge_conflicts_by_tree_with_base_sha(
        &self,
        base_sha: &str,
        branch_head_sha: &str,
        tree_sha: &str,
    ) -> anyhow::Result<bool> {
        let key = format!("{branch_head_sha}+{tree_sha}");
        if let Some(cached) = super::sha_cache::merge_tree(self, base_sha, &key) {
            return Ok(matches!(cached, MergeTreeOutcome::Conflict));
        }
        // The ephemeral commit's only parent is the branch HEAD, so the two
        // share a merge-base with `base_sha`.
        if self.merge_base_by_sha(base_sha, branch_head_sha)?.is_none() {
            return Ok(true);
        }

        // Cache miss — create an ephemeral commit so merge-tree can resolve
        // the merge-base. The commit is unreferenced and will be GC'd, so its
        // identity is a fixed placeholder: `commit-tree` otherwise fails in a
        // repo with no `user.name`/`user.email` it can find or auto-detect.
        let head_commit = self.run_command(&[
            "-c",
            "user.name=worktrunk",
            "-c",
            "user.email=worktrunk@localhost",
            "commit-tree",
            tree_sha,
            "-p",
            branch_head_sha,
            "-m",
            "",
        ])?;

        // No other caller passes the ephemeral commit, so this probe skips the
        // in-memory memo.
        Ok(matches!(
            self.compute_merge_tree_outcome(base_sha, head_commit.trim(), Some(&key))?,
            MergeTreeOutcome::Conflict
        ))
    }

    /// The outcome of `git merge-tree --write-tree <a> <b>`: one a probe
    /// recorded, else a fresh one from [`Self::probed_merge_tree_outcome`].
    /// The conflict, integration and `^…±` checks all read it; see
    /// [`crate::git::merge_tree_probe`].
    pub(super) fn merge_tree_outcome(&self, a: &str, b: &str) -> anyhow::Result<MergeTreeOutcome> {
        match super::sha_cache::merge_tree(self, a, b) {
            Some(outcome) => Ok(outcome),
            None => self.probed_merge_tree_outcome(a, b),
        }
    }

    /// The outcome of a merge-tree probe this process ran, so its tree is in
    /// this process's object store. The in-memory
    /// [`RepoCache::merge_tree`](super::RepoCache::merge_tree) entry lock
    /// collapses concurrent callers for the same pair to one probe.
    pub(super) fn probed_merge_tree_outcome(
        &self,
        a: &str,
        b: &str,
    ) -> anyhow::Result<MergeTreeOutcome> {
        // Keyed in call order: every call site passes `(target, branch)`.
        let outcome = self
            .cache
            .merge_tree
            .entry((a.to_string(), b.to_string()))
            .or_try_insert_with(|| self.compute_merge_tree_outcome(a, b, None))?;
        Ok(outcome.clone())
    }

    /// Run a fresh merge-tree probe for `(a, b)`, recorded under `(a, b)`, or
    /// under `dirty_key` for a dirty worktree's ephemeral probe commit `b`.
    fn compute_merge_tree_outcome(
        &self,
        a: &str,
        b: &str,
        dirty_key: Option<&str>,
    ) -> anyhow::Result<MergeTreeOutcome> {
        // Not signalled on cancellation: a merge driver interrupted mid-run
        // strands `.merge_file_*` temp files in the worktree (#4273). In the
        // `wt` binary the probe runs under `wt _merge-tree-probe`, which
        // records the outcome itself, so a probe that outlives this process
        // still answers the next run (#4585).
        let configure = |cmd: Cmd| {
            self.with_object_store_env(
                cmd.current_dir(&self.discovery_path)
                    .context(self.logging_context())
                    .finish_once_started(),
            )
        };
        let dir = super::sha_cache::merge_tree_dir(self);
        let key = dirty_key.unwrap_or(b);
        // Only `^…±` reads the line counts, and only for a full checkout.
        let count = dirty_key.is_none() && self.sparse_checkout_paths().is_empty();
        let Some(program) = merge_tree_probe::supervisor_program() else {
            let git = |args: &[&str]| configure(Cmd::new("git").args(args));
            return merge_tree_probe::probe(git, &dir, a, b, key, count);
        };

        let args = merge_tree_probe::supervisor_args(&dir, a, b, key, count);
        let output = configure(Cmd::new(program).args(args))
            .run()
            .with_context(|| format!("Failed to execute: {}", program.display()))?;
        if !output.status.success() {
            // The supervisor relays the failing git command's stderr and exit
            // status.
            let args = ["merge-tree", "--write-tree", a, b];
            return Err(crate::git::CommandError::from_failed_output("git", &args, &output).into());
        }
        serde_json::from_slice(&output.stdout)
            .context("Failed to read the merge-tree probe's outcome")
    }

    /// Check if merging a branch into target would add anything (not already integrated).
    ///
    /// Caller must pass commit SHAs for both `branch` and `target`.
    ///
    /// Returns:
    /// - `Ok(Some(true))` if merging would change the target
    /// - `Ok(Some(false))` if merging would NOT change target (branch is already integrated)
    /// - `Ok(None)` if merge-tree conflicted (caller should try patch-id fallback)
    fn would_merge_add_to_target(
        &self,
        branch: &str,
        target: &str,
    ) -> anyhow::Result<Option<bool>> {
        match self.merge_tree_outcome(target, branch)? {
            // Conflicts — caller should try patch-id fallback.
            MergeTreeOutcome::Conflict => Ok(None),
            MergeTreeOutcome::Clean { tree, .. } => {
                // If the merge result differs from target's tree, merging would
                // add something (the branch is not already integrated). The
                // target is shared across every `wt list` row, so resolve its
                // tree through the in-memory repo cache — peeled once, not once
                // per row (see [`Self::commit_to_tree_sha`]).
                let target_tree = self.commit_to_tree_sha(target)?;
                Ok(Some(tree != target_tree))
            }
        }
    }

    /// Whether `$GIT_COMMON_DIR/info/attributes` sets a `merge=<driver>` rule.
    ///
    /// Git loads `$GIT_COMMON_DIR/info/attributes` even when `--attr-source`
    /// points at the empty tree and `core.attributesFile` and system
    /// attributes are disabled. Any non-comment `merge=<driver>` attribute
    /// there (including a `[attr]` macro definition) would still affect
    /// [`Self::driverless_merge_adds_to_target`]. Unreadable files (other than
    /// missing) fail closed.
    fn info_attributes_has_merge_rule(&self) -> bool {
        let bytes = match std::fs::read(self.git_common_dir().join("info/attributes")) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        };
        String::from_utf8_lossy(&bytes).lines().any(|line| {
            let trimmed = line.trim_start();
            !trimmed.starts_with('#')
                && trimmed
                    .split_whitespace()
                    .skip(1)
                    .any(|attr| attr.starts_with("merge="))
        })
    }

    /// Confirm a merge that adds nothing without merge drivers.
    ///
    /// A custom merge driver (such as `merge=ours`) or Git's built-in
    /// `merge=union` can discard or retain lines so the merged tree matches
    /// `target`'s tree even when `branch`'s changes never landed. Re-running
    /// `git merge-tree --write-tree` against the empty attribute tree with
    /// global/system attributes and `merge.default` cleared uses Git's
    /// built-in 3-way text merge strictly in memory, writing no `.merge_file_*`
    /// files. Clearing `merge.default=` (rather than setting `text`) also
    /// prevents a configured `merge.text.driver` from running.
    ///
    /// Returns as [`Self::would_merge_add_to_target`] does.
    fn driverless_merge_adds_to_target(
        &self,
        branch: &str,
        target: &str,
    ) -> anyhow::Result<Option<bool>> {
        let attr_source = format!("--attr-source={}", self.empty_tree_sha()?);
        let args = [
            attr_source.as_str(),
            "-c",
            "core.attributesFile=",
            "-c",
            "merge.default=",
            "merge-tree",
            "--write-tree",
            target,
            branch,
        ];
        let output = self
            .with_object_store_env(
                Cmd::new("git")
                    .args(args)
                    .env("GIT_ATTR_NOSYSTEM", "1")
                    .current_dir(&self.discovery_path)
                    .context(self.logging_context()),
            )
            .run()
            .context("Failed to execute: git merge-tree")?;
        match output.status.code() {
            Some(0) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let tree = stdout.lines().next().unwrap_or("").trim();
                Ok(Some(tree != self.commit_to_tree_sha(target)?))
            }
            Some(1) => Ok(None),
            _ => Err(crate::git::CommandError::from_failed_output("git", &args, &output).into()),
        }
    }

    /// Detect squash and rebase merges via patch-id matching.
    ///
    /// Two checks share the patch-ids of the target's commits since the merge
    /// base:
    ///
    /// - **Squash**: the combined diff of the whole branch
    ///   (`diff-tree -p merge-base branch`) has the same patch-id as a single
    ///   target commit.
    /// - **Per-commit**: every commit of the branch has the same patch-id as a
    ///   distinct target commit (see [`every_commit_has_twin`]) — a rebase merge
    ///   (GitHub "Rebase and merge", Bitbucket "Rebase, fast-forward") or
    ///   cherry-picks, which land the branch's commits under new SHAs.
    ///
    /// Both sides of each comparison generate their diffs with `git diff-tree`
    /// (plumbing), so the patch-ids are immune to the user's `diff.*` git
    /// config — see [`Self::patch_ids_from`].
    ///
    /// Only runs when `merge-tree` conflicts (both sides modified the same files),
    /// since `MergeAddsNothing` handles the non-conflict case. Cost scales with the
    /// number of commits on target since the merge-base (`git diff-tree`), so it is
    /// capped at [`PATCH_ID_SCAN_MAX_COMMITS`].
    ///
    /// Returns `Ok(true)` if either check finds a match on the target, `Ok(false)`
    /// otherwise (including when the target history is too deep to scan —
    /// conservative). A failing git command propagates as `Err`; the caller
    /// treats that as no match.
    fn is_merged_via_patch_id(
        &self,
        merge_base: &str,
        branch_sha: &str,
        target_sha: &str,
    ) -> anyhow::Result<bool> {
        // When ahead/behind is already cached, `behind` is a lower bound on
        // `|merge_base..target_sha|` (even with multiple merge bases). Skip
        // the bounded `rev-list` immediately when `behind` already exceeds
        // the scan cap.
        let cached_behind = self
            .cache
            .ahead_behind
            .get(&(target_sha.to_string(), branch_sha.to_string()))
            .map(|entry| entry.1)
            .or_else(|| {
                super::sha_cache::ahead_behind(self, target_sha, branch_sha)
                    .map(|(_, behind)| behind)
            });
        if cached_behind.is_some_and(|behind| behind > PATCH_ID_SCAN_MAX_COMMITS) {
            return Ok(false);
        }

        let max_count = format!("--max-count={}", PATCH_ID_SCAN_MAX_COMMITS + 1);
        let range = format!("{merge_base}..{target_sha}");
        let rev_list = self.run_command(&["rev-list", &max_count, &range])?;
        let target_commits: Vec<&str> = rev_list.lines().filter(|line| !line.is_empty()).collect();
        if target_commits.len() > PATCH_ID_SCAN_MAX_COMMITS {
            tracing::debug!(
                "skipping patch-id check: {range} exceeds cap of {PATCH_ID_SCAN_MAX_COMMITS} commits"
            );
            return Ok(false);
        }

        // The branch's squashed patch-id depends only on `(merge_base, branch_sha)`,
        // stored per key so concurrent conflicting branches never rewrite the
        // shared target-commit map. `--full-index` pins binary blob OIDs so
        // cached patch-ids stay invariant across `core.abbrev` changes.
        let branch_pid =
            if let Some(pid) = super::sha_cache::branch_patch_id(self, merge_base, branch_sha) {
                pid
            } else {
                let branch_pids = self.patch_ids_from(
                    &PlumbingDiff::Tree.args(&[
                        "--patch",
                        "--full-index",
                        merge_base,
                        branch_sha,
                        "--",
                    ]),
                    None,
                )?;
                let Some(pid) = branch_pids.split_whitespace().next() else {
                    return Ok(false);
                };
                super::sha_cache::put_branch_patch_id(self, merge_base, branch_sha, pid);
                pid.to_owned()
            };

        // The branch's own commits, for the per-commit check. A one-commit
        // branch is already covered by `branch_pid`, and a branch with more
        // commits than the target gained can't have a distinct twin for each.
        let max_count = format!("--max-count={}", target_commits.len() + 1);
        let range = format!("{merge_base}..{branch_sha}");
        let rev_list = self.run_command(&["rev-list", &max_count, &range])?;
        let mut branch_commits: Vec<&str> =
            rev_list.lines().filter(|line| !line.is_empty()).collect();
        if !(2..=target_commits.len()).contains(&branch_commits.len()) {
            branch_commits.clear();
        }

        // Hold `commit_patch_ids` across the batch diff for uncached commits so
        // each commit is diffed at most once per run and persisted across runs
        // (advancing `main` by one commit only diffs that one new commit).
        let mut guard = self
            .cache
            .commit_patch_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let map = guard.get_or_insert_with(|| super::sha_cache::commit_patch_ids(self));

        let is_merged = |patch_ids: &IndexMap<String, Option<String>>| {
            let is_squash = |sha: &&str| {
                patch_ids.get(*sha).and_then(Option::as_deref) == Some(branch_pid.as_str())
            };
            target_commits.iter().any(is_squash)
                || (!branch_commits.is_empty()
                    && every_commit_has_twin(patch_ids, &branch_commits, &target_commits))
        };
        if is_merged(map) {
            return Ok(true);
        }

        let missing: Vec<&str> = target_commits
            .iter()
            .chain(&branch_commits)
            .copied()
            .filter(|sha| !map.contains_key(*sha))
            .collect();
        if missing.is_empty() {
            return Ok(false);
        }

        let mut stdin = String::with_capacity(missing.len() * 41);
        for sha in &missing {
            stdin.push_str(sha);
            stdin.push('\n');
        }
        let patch_ids = self.patch_ids_from(
            &PlumbingDiff::Tree.args(&["--stdin", "--patch", "--full-index"]),
            Some(stdin.into_bytes()),
        )?;

        // `git rev-list` lists newest-first; insert oldest-first, the branch's
        // commits before the target's that other branches also read, so
        // trimming from the front evicts the least useful entries first.
        for sha in missing.iter().rev() {
            map.insert((*sha).to_string(), None);
        }
        for line in patch_ids.lines() {
            let mut parts = line.split_whitespace();
            if let (Some(pid), Some(sha)) = (parts.next(), parts.next()) {
                map.insert(sha.to_owned(), Some(pid.to_owned()));
            }
        }

        // Decide before persisting, which can trim entries from `map`.
        let matched = is_merged(map);
        super::sha_cache::put_commit_patch_ids(self, map);
        Ok(matched)
    }

    /// Pipe the output of `git <args>` directly into `git patch-id --verbatim`
    /// and return the patch-id output. `stdin`, when set, feeds `git <args>`'s
    /// standard input — used to pass a `git rev-list` commit list into
    /// `git diff-tree --stdin`.
    ///
    /// The intermediate diff never passes through this process — it flows from
    /// one git child to the other via an OS pipe. Keeps raw diffs out of our
    /// `-vv` debug stream (where `log_output` would otherwise dump every line
    /// of `git diff-tree -p`).
    ///
    /// Uses `--verbatim` (not `--stable`) to avoid false positives from
    /// whitespace normalization — `--stable` strips whitespace, so
    /// tabs-vs-spaces would produce matching patch-ids even though the content
    /// differs.
    fn patch_ids_from(&self, args: &[&str], stdin: Option<Vec<u8>>) -> anyhow::Result<String> {
        let mut source = Cmd::new("git")
            .args(args.iter().copied())
            .current_dir(&self.discovery_path)
            .context(self.logging_context());
        if let Some(data) = stdin {
            source = source.stdin_bytes(data);
        }
        let sink = Cmd::new("git")
            .args(["patch-id", "--verbatim"])
            .current_dir(&self.discovery_path)
            .context(self.logging_context());
        let (source_output, sink_output) = source
            .pipe_into(sink)
            .context("Failed to compute patch-id")?;
        // A failed source (bad ref, I/O error) truncates the stream fed to
        // patch-id, which would then emit a bogus non-empty patch-id.
        if !source_output.status.success() {
            bail!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&source_output.stderr).trim()
            );
        }
        if !sink_output.status.success() {
            bail!(
                "git patch-id --verbatim failed: {}",
                String::from_utf8_lossy(&sink_output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&sink_output.stdout).into_owned())
    }

    /// Combined merge-tree + patch-id integration probe.
    ///
    /// Single implementation of the merge-tree → patch-id fallback sequence,
    /// used by both `wt list` (parallel tasks) and `wt remove`/`wt merge`
    /// (sequential via [`compute_integration_lazy`]).
    ///
    /// The probe result depends only on the two committed trees (the patch-id
    /// fallback reads commits in `merge_base..target`, also a pure function of
    /// the two SHAs), except when `$GIT_COMMON_DIR/info/attributes` sets a
    /// `merge=<driver>` rule — in that case confirmation falls back to patch-id
    /// without writing to the SHA cache because `info/attributes` is untracked
    /// local state. Asymmetric: branch first, then target — the merge-tree
    /// result is compared against target's tree.
    pub fn merge_integration_probe_by_sha(
        &self,
        branch_sha: &str,
        target_sha: &str,
    ) -> anyhow::Result<MergeProbeResult> {
        if let Some(cached) = super::sha_cache::integration_probe(self, branch_sha, target_sha) {
            return Ok(cached);
        }

        // Orphan branches (no common ancestor) can't be merge-tree simulated
        // (git exits 128 with "refusing to merge unrelated histories") and have
        // no merge-base for patch-id either. Short-circuit without persisting —
        // `merge_base_by_sha` already caches the ancestry relation.
        let Some(merge_base) = self.merge_base_by_sha(target_sha, branch_sha)? else {
            return Ok(MergeProbeResult {
                would_merge_add: true,
                is_patch_id_match: false,
            });
        };

        // An ancestor or identical tree already adds nothing regardless of merge
        // drivers — short-circuit before running merge-tree.
        if merge_base == branch_sha
            || self.commit_to_tree_sha(branch_sha)? == self.commit_to_tree_sha(target_sha)?
        {
            return Ok(MergeProbeResult {
                would_merge_add: false,
                is_patch_id_match: false,
            });
        }

        // Pure fast-forward (`target` is an ancestor of `branch`) with a
        // different tree: merging produces `branch`'s tree without conflicts
        // and definitely changes `target` — skip `merge-tree`.
        if merge_base == target_sha {
            return Ok(MergeProbeResult {
                would_merge_add: true,
                is_patch_id_match: false,
            });
        }

        let mut merge_result = self.would_merge_add_to_target(branch_sha, target_sha)?;
        let mut cacheable = true;
        if merge_result == Some(false) {
            if self.info_attributes_has_merge_rule() {
                merge_result = None;
                cacheable = false;
            } else {
                merge_result = self.driverless_merge_adds_to_target(branch_sha, target_sha)?;
            }
        }
        let result = match merge_result {
            Some(would_add) => MergeProbeResult {
                would_merge_add: would_add,
                is_patch_id_match: false,
            },
            None => {
                // merge-tree conflicted — try patch-id fallback.
                // Patch-id errors are non-fatal: if we can't compute patch-ids,
                // conservatively report no match (branch appears not integrated).
                let matched = match self.is_merged_via_patch_id(&merge_base, branch_sha, target_sha)
                {
                    Ok(matched) => matched,
                    Err(_) => {
                        #[cfg(unix)]
                        crate::signal_forwarder::check_cancelled()?;
                        cacheable = false;
                        false
                    }
                };
                MergeProbeResult {
                    would_merge_add: true,
                    is_patch_id_match: matched,
                }
            }
        };
        if cacheable {
            super::sha_cache::put_integration_probe(self, branch_sha, target_sha, result);
        }
        Ok(result)
    }

    /// Resolve the integration targets for `wt list`'s status column.
    ///
    /// Mirrors the local/upstream branching in
    /// [`Self::integration_reason`] so the column's yes/no answer agrees
    /// with the safety path in `wt remove` / `wt merge`. The relationship
    /// determines whether a single ref or a (primary, secondary) pair is
    /// returned:
    ///
    /// - No upstream / local==upstream: primary = local, secondary = None.
    /// - Local strictly behind upstream: primary = upstream (superset).
    /// - Upstream strictly behind local: primary = local (superset).
    /// - Diverged: primary = local, secondary = upstream — both are checked
    ///   so a branch merged into either side counts as integrated.
    ///
    /// Ancestry probes resolve through the snapshot so a just-updated
    /// local target's relationship is observed correctly, matching
    /// [`Self::integration_reason`].
    ///
    /// Returns `None` when the default branch cannot be determined.
    pub fn integration_targets(&self, snapshot: &RefSnapshot) -> Option<IntegrationTargets> {
        let target = self.default_branch()?;
        let upstream = snapshot.upstream_of(&target).map(str::to_string);

        let target_sha = self.resolve_through(Some(snapshot), &target).ok()?;

        let (primary, secondary) = match upstream {
            None => (target, None),
            Some(u) => {
                let upstream_sha = self.resolve_through(Some(snapshot), &u).ok()?;
                if target_sha == upstream_sha {
                    (target, None)
                } else if self
                    .is_ancestor_by_sha(&target_sha, &upstream_sha)
                    .unwrap_or(false)
                {
                    (u, None)
                } else if self
                    .is_ancestor_by_sha(&upstream_sha, &target_sha)
                    .unwrap_or(false)
                {
                    (target, None)
                } else {
                    (target, Some(u))
                }
            }
        };

        Some(IntegrationTargets { primary, secondary })
    }

    /// The upstream-aware comparison base for the diff/summary preview panes,
    /// resolved once and memoized (the base is repo-wide, like the default
    /// branch). Returns `None` when no default branch can be determined.
    ///
    /// Selects the base via the shared [`select_comparison_base`] rule
    /// ([`IntegrationTargets::primary`] else the raw local default), so the
    /// preview panes and the `wt list` columns can't pick different bases.
    /// Builds a [`RefSnapshot`] from the branch inventories on first call
    /// unless already primed via [`Self::prime_comparison_base`]; safe in the
    /// read-only preview contexts that use it (wt doesn't move refs there).
    /// Fully local — no network.
    fn comparison_base(&self) -> Option<&ComparisonBase> {
        self.cache
            .comparison_base
            .get_or_init(|| self.resolve_comparison_base())
            .as_ref()
    }

    /// Seed the memoized comparison base from an already-captured snapshot, so
    /// the diff/summary preview panes reuse the `wt list` collector's ref scan
    /// instead of capturing their own (both share one `Arc<RepoCache>`).
    /// Idempotent — a no-op once the base is resolved; the lazy
    /// `comparison_base` path remains the fallback for callers that preview
    /// without collecting first.
    pub fn prime_comparison_base(&self, snapshot: &RefSnapshot) {
        self.cache
            .comparison_base
            .get_or_init(|| self.comparison_base_from(snapshot));
    }

    fn resolve_comparison_base(&self) -> Option<ComparisonBase> {
        // No default branch → no comparison base; skip the ref scan entirely.
        self.default_branch()?;
        let snapshot = self.inventory_snapshot().ok()?;
        self.comparison_base_from(&snapshot)
    }

    /// Resolve the comparison base from a captured snapshot. The shared core of
    /// the lazy [`Self::resolve_comparison_base`] (builds its own snapshot)
    /// and [`Self::prime_comparison_base`] (reuses the collector's), so both
    /// select the base by the same [`select_comparison_base`] rule.
    fn comparison_base_from(&self, snapshot: &RefSnapshot) -> Option<ComparisonBase> {
        let targets = self.integration_targets(snapshot);
        let default_branch = self.default_branch();
        let name = select_comparison_base(targets.as_ref(), default_branch.as_deref())?.to_string();
        // No usable base if the name won't resolve (a stale
        // `worktrunk.default-branch` pointing at a deleted branch) — return
        // `None` so the panes skip the branch diff rather than render a
        // guaranteed-empty range against a missing ref.
        let sha = self.resolve_through(Some(snapshot), &name).ok()?;
        Some(ComparisonBase { name, sha })
    }

    /// The empty tree's object id in this repository's object format.
    pub(super) fn empty_tree_sha(&self) -> anyhow::Result<&'static str> {
        Ok(
            match self.config_value("extensions.objectFormat")?.as_deref() {
                Some("sha256") => EMPTY_TREE_SHA256,
                _ => EMPTY_TREE_SHA1,
            },
        )
    }

    /// The tree-ish an index is compared against for staged changes: `head`,
    /// or the empty tree when `head` is `None` (an unborn branch).
    ///
    /// Porcelain `git diff --cached` picks this itself; plumbing
    /// (`diff-index --cached`) needs it spelled out.
    pub(super) fn index_base_for(&self, head: Option<String>) -> anyhow::Result<String> {
        match head {
            Some(head) => Ok(head),
            None => Ok(self.empty_tree_sha()?.to_string()),
        }
    }

    /// Resolve how to diff a branch's content against the mainline for the
    /// diff/summary preview panes. `head` is a resolved commit SHA. See
    /// [`BranchDiffSpec`]. Returns `None` when there's no comparison base (no
    /// default branch, or its ref won't resolve).
    pub fn branch_diff_spec(&self, head: &str) -> Option<BranchDiffSpec> {
        let base = self.comparison_base()?;
        let base_sha = base.sha.as_str();

        // Orphan (no merge base with the base): diff the full content against
        // the empty tree. A merge-base *error* (invalid/unreachable object) is
        // NOT an orphan — leave the base unresolved so the panes report the
        // failure rather than dumping the whole tree as "the branch".
        let (diff_base, cache_sha) = match self.merge_base_by_sha(base_sha, head) {
            Ok(None) => {
                let empty_tree = self.empty_tree_sha().ok()?;
                (Some(empty_tree.to_string()), empty_tree.to_string())
            }
            Ok(Some(merge_base)) => (Some(merge_base), base_sha.to_string()),
            Err(_) => (None, base_sha.to_string()),
        };

        Some(BranchDiffSpec {
            diff_base,
            base_name: base.name.clone(),
            cache_sha,
        })
    }

    /// Resolve a tree spec (e.g. `"refs/heads/main^{tree}"`) to its tree SHA.
    /// Uncached — tree resolution is cheap (~1 ms) and stale-prone if memoized
    /// against a moving ref name. When the input is a commit SHA, prefer
    /// [`Self::commit_to_tree_sha`], which memoizes the immutable commit→tree
    /// mapping.
    pub(super) fn rev_parse_tree(&self, spec: &str) -> anyhow::Result<String> {
        Ok(self
            .run_command(&["rev-parse", "--verify", "--end-of-options", spec])?
            .trim()
            .to_string())
    }

    /// Resolve a commit SHA to its tree SHA, memoized in the in-memory repo
    /// cache (get-or-create — the same lock-free pattern as
    /// [`Self::merge_base_by_sha`]).
    ///
    /// Unlike [`Self::rev_parse_tree`], the input is a commit SHA, so the
    /// commit→tree mapping is content-addressed and never stale within a
    /// process — a `git` object's tree is immutable. Caching it dedups the
    /// `wt list` hot path, where every branch row peels the *same*
    /// default-branch tip to its tree inside
    /// [`Self::would_merge_add_to_target`]; without the cache that is one
    /// identical `rev-parse` subprocess per row.
    ///
    /// On the `wt list` path this cache is **primed in bulk** by
    /// [`Self::commit_details_many`] (the pre-skeleton `git log` batch reads
    /// `%T` for every item head + the default-branch tip), so the per-row
    /// lookups here are memory hits and fire no subprocess at all. This method
    /// remains the fallback for any SHA the batch didn't cover.
    ///
    /// In-memory rather than the persistent `sha_cache`: on the hot path the
    /// batch above already resolves it fork-free, so disk persistence would
    /// save only the rare off-batch miss. The `Entry` match holds the shard
    /// lock across check-and-insert so the first miss computes once and every
    /// concurrent row reads it — no cold-start race.
    fn commit_to_tree_sha(&self, commit_sha: &str) -> anyhow::Result<String> {
        use dashmap::mapref::entry::Entry;
        match self.cache.commit_tree.entry(commit_sha.to_string()) {
            Entry::Occupied(e) => Ok(e.get().clone()),
            Entry::Vacant(e) => {
                let tree = self.rev_parse_tree(&format!("{commit_sha}^{{tree}}"))?;
                Ok(e.insert(tree).clone())
            }
        }
    }

    /// Resolve a ref to its commit SHA. Uncached — callers that want
    /// SHA-stable lookups for an entire command should capture a
    /// [`RefSnapshot`] up front and resolve through it.
    pub fn rev_parse_commit(&self, r: &str) -> anyhow::Result<String> {
        Ok(self
            .run_command(&["rev-parse", "--verify", "--end-of-options", r])?
            .trim()
            .to_string())
    }

    /// Resolve a ref name to its commit SHA through `snapshot`, falling back
    /// to an uncached `git rev-parse` for refs the snapshot doesn't
    /// carry (HEAD, raw SHAs, tags, transient rebase commits) or when there is
    /// no snapshot.
    pub fn resolve_through(
        &self,
        snapshot: Option<&RefSnapshot>,
        name: &str,
    ) -> anyhow::Result<String> {
        match snapshot.and_then(|snapshot| snapshot.resolve(name)) {
            Some(sha) => Ok(sha.to_string()),
            None => self.rev_parse_commit(name),
        }
    }

    /// Resolve a ref to its commit SHA, skipping git when the input already
    /// looks like a full hex SHA (SHA-1 or SHA-256).
    pub(super) fn resolve_to_commit_sha(&self, r: &str) -> anyhow::Result<String> {
        if is_hex_commit_sha(r) {
            return Ok(r.to_string());
        }
        self.rev_parse_commit(r)
    }

    /// How to name `target` to git: a local branch by its full ref, and
    /// anything else (a tag, a remote-tracking branch, a SHA) as it was given.
    ///
    /// Git reads a bare name as a tag before a branch, so a branch that shares
    /// its name with a tag needs its full ref.
    pub fn target_ref(&self, target: &str) -> anyhow::Result<String> {
        let branch_ref = format!("refs/heads/{target}");
        Ok(if self.ref_exists(&branch_ref)? {
            branch_ref
        } else {
            target.to_string()
        })
    }

    /// The target's upstream, when the current branch's history extends past
    /// the local `target_branch` ref into it — the #3519 stale-local-target
    /// topology.
    ///
    /// The rewrite steps (`wt step squash`, `wt step rebase`, and `wt merge`
    /// through them), and `wt step diff` previewing them, measure "the
    /// branch's own commits" as
    /// `merge-base(target, HEAD)..HEAD`. When the local target ref lags its
    /// upstream (e.g. the primary checkout's `main` left behind `origin/main`)
    /// and the branch was built on the newer upstream tip, that span sweeps in
    /// commits the upstream already contains — folding (squash) or replaying
    /// (rebase) them would duplicate published history under new SHAs. Callers
    /// measure against the returned upstream instead, which keeps the span to
    /// the branch's own commits; `wt merge`'s final fast-forward then carries
    /// the local target through the upstream commits by their real SHAs.
    ///
    /// Detected locally, with no fetch (worktrunk is local-first): returns
    /// `Some(upstream)` (short name, e.g. `origin/main`) when the target branch
    /// has a configured upstream and `merge-base(HEAD, upstream)` is not an
    /// ancestor of the local `target` ref — i.e. the local-target span would
    /// reach commits the upstream already has. `None` — measure against the
    /// local target as usual — for a legitimately-diverged local target whose
    /// span holds only the branch's own commits (the fork point is still an
    /// ancestor of the local target), an orphan branch with no shared history,
    /// a non-branch target (an explicit `origin/main` has no upstream of its
    /// own), or a target with no upstream at all.
    pub fn span_upstream(&self, target_branch: &str) -> anyhow::Result<Option<String>> {
        // `upstream()` already excludes a `[gone]` upstream, so a `Some` value
        // is a live remote-tracking ref that `merge_base` resolves locally — no
        // fetch, and no separate existence check.
        let Some(upstream) = self.branch(target_branch).upstream()? else {
            return Ok(None);
        };
        let target_sha = self.rev_parse_commit(&format!("refs/heads/{target_branch}"))?;
        let head = self
            .current_worktree()
            .run_command(&["rev-parse", "HEAD"])?;
        match self.merge_base(head.trim(), &upstream)? {
            Some(fork_point) if !self.is_ancestor_by_sha(&fork_point, &target_sha)? => {
                Ok(Some(upstream))
            }
            _ => Ok(None),
        }
    }

    /// Check if a branch is integrated into a target.
    ///
    /// Combines [`compute_integration_lazy()`] and [`check_integration()`], and
    /// considers both the local target and its upstream so a branch counts as
    /// integrated whether it was merged locally OR remotely.
    ///
    /// Behavior depends on how local and upstream relate:
    ///
    /// - No upstream, or upstream at the same commit: check local only.
    /// - Local is an ancestor of upstream (local strictly behind): upstream is
    ///   a superset, so check upstream only — anything in local is also in
    ///   upstream.
    /// - Upstream is an ancestor of local (upstream strictly behind): local is
    ///   a superset, so check local only.
    /// - Diverged (neither is an ancestor): check local first; if not
    ///   integrated, also check upstream. The branch is integrated if either
    ///   matches.
    ///
    /// The "diverged → OR" case is the safety-critical one. After `wt merge`
    /// updates local main, local and upstream diverge until the merge is
    /// pushed; checking only one side would falsely report the just-merged
    /// branch as unmerged.
    ///
    /// Uses lazy evaluation with short-circuit: stops as soon as any check
    /// confirms integration, avoiding expensive operations like merge
    /// simulation when cheaper checks succeed.
    ///
    /// Returns `(effective_target, reason)` where:
    /// - `effective_target` is the ref that actually matched (the local target
    ///   when local matches or the branch is unmerged; the upstream ref when
    ///   only upstream matches).
    /// - `reason` is `Some(reason)` if integrated, `None` if not.
    ///
    /// # Example
    /// ```no_run
    /// use worktrunk::git::Repository;
    ///
    /// let repo = Repository::current()?;
    /// let snapshot = repo.capture_refs()?;
    /// let (effective_target, reason) = repo.integration_reason(&snapshot, "feature", "main")?;
    /// if let Some(r) = reason {
    ///     println!("Branch integrated into {}: {}", effective_target, r.description());
    /// }
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn integration_reason(
        &self,
        snapshot: &RefSnapshot,
        branch: &str,
        target: &str,
    ) -> anyhow::Result<(String, Option<IntegrationReason>)> {
        // Resolve upstream once. Errors and "no upstream" both collapse to None.
        let upstream = snapshot
            .upstream_of(target)
            .map(str::to_string)
            .or_else(|| self.branch(target).upstream().ok().flatten());

        // Decide whether to check local, upstream, or both. All ancestor
        // probes go through SHAs resolved at the snapshot — by construction,
        // the snapshot reflects ref state at capture time, so a freshly
        // captured snapshot post-`update-ref` observes the new local target
        // SHA correctly. (PR #2507's `ref_is_ancestor` workaround dissolves
        // here.)
        let target_sha = self
            .resolve_through(Some(snapshot), target)
            .map_err(|err| self.missing_default_branch_error(target).unwrap_or(err))?;

        let (check_local, fallback_upstream) = match upstream {
            None => (true, None),
            Some(u) => {
                let upstream_sha = self.resolve_through(Some(snapshot), &u)?;
                if target_sha == upstream_sha {
                    (true, None)
                } else if self.is_ancestor_by_sha(&target_sha, &upstream_sha)? {
                    // Local strictly behind upstream — upstream is the superset.
                    let signals = compute_integration_lazy(self, snapshot, branch, &u)?;
                    return Ok((u, check_integration(&signals)));
                } else if self.is_ancestor_by_sha(&upstream_sha, &target_sha)? {
                    // Upstream strictly behind local — local is the superset.
                    (true, None)
                } else {
                    // Diverged — check local first, fall back to upstream.
                    (true, Some(u))
                }
            }
        };

        if check_local
            && let Some(reason) =
                check_integration(&compute_integration_lazy(self, snapshot, branch, target)?)
        {
            return Ok((target.to_string(), Some(reason)));
        }

        if let Some(upstream) = fallback_upstream
            && let Some(reason) = check_integration(&compute_integration_lazy(
                self, snapshot, branch, &upstream,
            )?)
        {
            return Ok((upstream, Some(reason)));
        }

        Ok((target.to_string(), None))
    }
}

/// Returns true when `s` is a full hex object name — 40 characters for a
/// SHA-1 repository, 64 for a SHA-256 one.
fn is_hex_commit_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod resolve_through_tests {
    use super::*;
    use crate::testing::TestRepo;

    #[test]
    fn failed_ancestor_query_is_not_cached_as_false() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        let head = test.git_output(&["rev-parse", "HEAD"]);
        let missing = "1111111111111111111111111111111111111111";
        assert!(super::super::sha_cache::merge_base(&repo, missing, &head).is_none());
        assert!(repo.is_ancestor_by_sha(missing, &head).is_err());
        assert!(super::super::sha_cache::merge_base(&repo, missing, &head).is_none());
    }

    /// Exercises the `git rev-parse` fallback when the snapshot doesn't
    /// carry the ref (e.g. `HEAD`, tags, raw SHAs). The protective
    /// `--verify --end-of-options` is on this call site too — keep this
    /// test honest about what shape rev-parse returns.
    #[test]
    fn falls_back_to_rev_parse_for_refs_not_in_snapshot() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        let snapshot = repo.capture_refs().unwrap();

        // `HEAD` isn't captured into the snapshot; the fallback resolves it
        // through git, producing the same SHA HEAD points at.
        let head_sha_via_fallback = repo.resolve_through(Some(&snapshot), "HEAD").unwrap();
        let head_sha_direct = repo.run_command(&["rev-parse", "HEAD"]).unwrap();
        assert_eq!(head_sha_via_fallback, head_sha_direct.trim());

        // Bogus ref → error (not a confusing "unknown option" — `--verify`
        // surfaces a clean "Needed a single revision" / "bad revision").
        assert!(
            repo.resolve_through(Some(&snapshot), "no-such-ref")
                .is_err()
        );
    }
}

#[cfg(test)]
mod commit_tree_cache_tests {
    use super::*;
    use crate::testing::TestRepo;

    /// The integration probe peels the target commit to its tree once and
    /// memoizes it in the in-memory repo cache, keyed by the target commit
    /// SHA — so the many `wt list` rows sharing one target don't each spawn
    /// `git rev-parse <target>^{tree}`.
    #[test]
    fn probe_caches_target_tree_in_memory() {
        let test = TestRepo::with_initial_commit();

        // Feature adds a file; main is unchanged. The merge is clean but adds
        // changes, so the probe reaches the Clean arm of
        // would_merge_add_to_target and resolves the target (main) tree.
        test.run_git(&["checkout", "-b", "feature"]);
        std::fs::write(test.root_path().join("new.txt"), "content\n").unwrap();
        test.run_git(&["add", "new.txt"]);
        test.run_git(&["commit", "-m", "Feature"]);
        test.run_git(&["checkout", "main"]);

        let feature_sha = test.git_output(&["rev-parse", "feature"]);
        let main_sha = test.git_output(&["rev-parse", "main"]);
        let main_tree = test.git_output(&["rev-parse", "main^{tree}"]);

        let repo = Repository::at(test.root_path()).unwrap();
        assert!(!repo.cache.commit_tree.contains_key(&main_sha));

        let probe = repo
            .merge_integration_probe_by_sha(&feature_sha, &main_sha)
            .unwrap();
        assert!(probe.would_merge_add, "clean merge adds the new file");

        // Target tree resolved once and cached under the target commit SHA.
        let cached = repo
            .cache
            .commit_tree
            .get(&main_sha)
            .map(|e| e.value().clone());
        assert_eq!(cached, Some(main_tree));
    }
}

#[cfg(test)]
mod hex_sha_tests {
    use super::is_hex_commit_sha;

    #[test]
    fn detects_full_hex_sha() {
        assert!(is_hex_commit_sha(
            "273f078bd20a09f1a524aae48fcb1771ceac9b5d"
        ));
    }

    #[test]
    fn detects_full_sha256() {
        assert!(is_hex_commit_sha(
            "8f434346648f6b96df89dda901c5176b10a6d83961dd3c1ac88b59b2dc327aa4"
        ));
    }

    #[test]
    fn rejects_branch_names() {
        assert!(!is_hex_commit_sha("main"));
        assert!(!is_hex_commit_sha("feature/foo"));
    }

    #[test]
    fn rejects_short_or_long() {
        assert!(!is_hex_commit_sha(
            "273f078bd20a09f1a524aae48fcb1771ceac9b5"
        ));
        assert!(!is_hex_commit_sha(
            "273f078bd20a09f1a524aae48fcb1771ceac9b5d0"
        ));
    }

    #[test]
    fn rejects_non_hex_chars() {
        assert!(!is_hex_commit_sha(
            "z73f078bd20a09f1a524aae48fcb1771ceac9b5d"
        ));
    }
}

#[cfg(test)]
mod patch_id_tests {
    use super::*;
    use crate::testing::TestRepo;
    use std::fmt::Write as _;

    /// Build the topology
    ///
    /// ```text
    /// base ─── feature  (file: A → B)
    ///   └────── squash ── pad1 ── … ── padN  = target  (each pad reuses parent's tree)
    /// ```
    ///
    /// via a single `git fast-import` stream — instant even at N = 2000, where
    /// running `git commit` once per pad would dominate the test.
    /// `merge_base(target, feature)` is `base`; `squash`'s combined patch
    /// equals `feature`'s; `rev-list --count base..target` is `1 + n_padding`.
    fn build(test: &TestRepo, n_padding: usize) {
        let mut s = String::new();
        s.push_str("blob\nmark :10\ndata 1\nA\n");
        s.push_str("blob\nmark :11\ndata 1\nB\n");
        writeln!(
            s,
            "commit refs/heads/base\nmark :1\ncommitter T <t@x> 1700000000 +0000\ndata 0\nM 100644 :10 file\n"
        )
        .unwrap();
        writeln!(
            s,
            "commit refs/heads/feature\nmark :2\ncommitter T <t@x> 1700000001 +0000\ndata 0\nfrom :1\nM 100644 :11 file\n"
        )
        .unwrap();
        writeln!(
            s,
            "commit refs/heads/target\nmark :3\ncommitter T <t@x> 1700000002 +0000\ndata 0\nfrom :1\nM 100644 :11 file\n"
        )
        .unwrap();
        for i in 0..n_padding {
            let mark = 4 + i;
            let parent = if i == 0 { 3 } else { mark - 1 };
            writeln!(
                s,
                "commit refs/heads/target\nmark :{mark}\ncommitter T <t@x> {} +0000\ndata 0\nfrom :{parent}\n",
                1_700_000_003 + i
            )
            .unwrap();
        }
        let output = test
            .git_command()
            .args(["fast-import", "--quiet"])
            .stdin_bytes(s.into_bytes())
            .run()
            .expect("fast-import spawn");
        assert!(
            output.status.success(),
            "fast-import failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn rev_parse(repo: &Repository, r: &str) -> String {
        repo.run_command(&["rev-parse", r])
            .unwrap()
            .trim()
            .to_string()
    }

    #[test]
    fn detects_squash_when_range_is_under_cap() {
        let test = TestRepo::new();
        // base..target = 2 commits (squash + one pad). Well under the cap.
        build(&test, 1);
        let repo = Repository::at(test.root_path()).unwrap();
        let merge_base = rev_parse(&repo, "refs/heads/target~2");
        let squash = rev_parse(&repo, "refs/heads/target~1");
        let feature = rev_parse(&repo, "refs/heads/feature");
        let target = rev_parse(&repo, "refs/heads/target");

        assert!(
            repo.is_merged_via_patch_id(&merge_base, &feature, &target)
                .unwrap(),
            "squash commit's patch-id matches feature's; should be detected within the cap"
        );

        // Target commits live in `commit-patch-id/entries.json` and the branch
        // range lives in per-key `branch-patch-id/`.
        let mut cached = super::super::sha_cache::commit_patch_ids(&repo);
        assert_eq!(cached.len(), 2);
        let squash_pid = cached
            .get(&squash)
            .and_then(Option::as_deref)
            .unwrap()
            .to_owned();
        assert_eq!(cached.get(&target), Some(&None));
        assert_eq!(
            super::super::sha_cache::branch_patch_id(&repo, &merge_base, &feature).as_deref(),
            Some(squash_pid.as_str()),
        );

        // Warm cross-run positive hit: a fresh Repository finds the match
        // directly in `commit-patch-id/entries.json` + `branch-patch-id/`.
        let repo_warm = Repository::at(test.root_path()).unwrap();
        assert!(
            repo_warm
                .is_merged_via_patch_id(&merge_base, &feature, &target)
                .unwrap(),
            "warm cross-run cache should match directly"
        );

        // An empty branch diff produces no patch-id and is not persisted.
        assert!(
            !repo_warm
                .is_merged_via_patch_id(&merge_base, &merge_base, &target)
                .unwrap(),
            "empty branch diff has no patch-id match"
        );
        assert_eq!(
            super::super::sha_cache::branch_patch_id(&repo_warm, &merge_base, &merge_base),
            None
        );

        // Tamper with the cached squash entry: first check a warm negative hit
        // (all target commits cached, no match), then advance target by one
        // uncached commit so a fresh Repository reuses the tampered entry AND
        // persists the newly added commit.
        cached.insert(squash.clone(), Some("0".repeat(40)));
        super::super::sha_cache::put_commit_patch_ids(&repo, &mut cached);
        let repo_tampered = Repository::at(test.root_path()).unwrap();
        assert!(
            !repo_tampered
                .is_merged_via_patch_id(&merge_base, &feature, &target)
                .unwrap(),
            "warm negative hit should respect tampered cached squash patch-id"
        );
        test.run_git(&["checkout", "target"]);
        test.run_git(&["commit", "--allow-empty", "-m", "extra pad"]);
        let target2 = rev_parse(&repo, "refs/heads/target");

        let repo2 = Repository::at(test.root_path()).unwrap();
        assert!(
            !repo2
                .is_merged_via_patch_id(&merge_base, &feature, &target2)
                .unwrap(),
            "tampered cached squash patch-id proves repo2 reused disk cache instead of recomputing"
        );
        let cached2 = super::super::sha_cache::commit_patch_ids(&repo2);
        assert_eq!(cached2.get(&target2), Some(&None));
    }

    #[test]
    fn bails_when_range_exceeds_cap() {
        let test = TestRepo::new();
        // base..target = 1 (squash) + PATCH_ID_SCAN_MAX_COMMITS pads — one
        // over the cap. The squash is still in the range; we just refuse to
        // walk that far. Asserting `false` while the under-cap case asserts
        // `true` pins the difference to the cap, not the topology.
        build(&test, PATCH_ID_SCAN_MAX_COMMITS);
        let repo = Repository::at(test.root_path()).unwrap();
        let merge_base = rev_parse(
            &repo,
            &format!("refs/heads/target~{}", PATCH_ID_SCAN_MAX_COMMITS + 1),
        );
        let feature = rev_parse(&repo, "refs/heads/feature");
        let target = rev_parse(&repo, "refs/heads/target");

        assert!(
            !repo
                .is_merged_via_patch_id(&merge_base, &feature, &target)
                .unwrap(),
            "should bail (return false) when base..target exceeds {PATCH_ID_SCAN_MAX_COMMITS}"
        );

        // When ahead/behind is already cached with behind > cap, skip
        // `rev-list` immediately (a bogus merge-base would fail if `rev-list` ran).
        super::super::sha_cache::put_ahead_behind(
            &repo,
            &target,
            &feature,
            (1, PATCH_ID_SCAN_MAX_COMMITS + 1),
        );
        let repo2 = Repository::at(test.root_path()).unwrap();
        assert!(
            !repo2
                .is_merged_via_patch_id(
                    "0000000000000000000000000000000000000000",
                    &feature,
                    &target,
                )
                .unwrap(),
            "cached behind > cap should return false before running rev-list"
        );
    }

    /// Squash-merge detection must not depend on the user's `diff.*` git
    /// config. `git patch-id --verbatim` hashes context lines, so the two
    /// sides of the comparison must generate their diffs identically. Both
    /// now use `git diff-tree` (plumbing — ignores `diff.context`,
    /// `diff.algorithm`, …); the target side once used `git log -p`
    /// (porcelain — honors them), so a repo with a non-default `diff.context`
    /// made `log -p` emit a different patch-id for a byte-identical change,
    /// and a genuinely squash-merged branch was reported as not integrated.
    ///
    /// This fixture sets non-default `diff.*` config in the repo's *local*
    /// config (hermetic — bites regardless of the machine's global git
    /// config) and builds a squash merge followed by a commit re-touching
    /// the same line, so `git merge-tree` conflicts and the patch-id
    /// fallback actually runs.
    #[test]
    fn detects_squash_merge_under_nondefault_diff_config() {
        let test = TestRepo::new();
        let repo = &test.repo;

        // `diff.context` is the active discriminator below; `diff.algorithm`
        // is set too, to prove immunity to that latent second trigger.
        test.run_git(&["config", "diff.context", "25"]);
        test.run_git(&["config", "diff.algorithm", "histogram"]);

        // A 60-line file: a one-line change in the middle yields a hunk
        // whose context window differs between `diff.context = 3` and `= 25`,
        // so the two diff generators produce different `--verbatim`
        // patch-ids unless both ignore the config.
        let path = test.path().join("file");
        let base: String = (1..=60).map(|i| format!("l{i}\n")).collect();
        std::fs::write(&path, &base).unwrap();
        test.run_git(&["add", "file"]);
        test.run_git(&["commit", "-m", "base"]);

        let changed = base.replace("l30\n", "FEATURE\n");

        // feature branch: the change that should be detected as integrated.
        test.run_git(&["checkout", "-b", "feature"]);
        std::fs::write(&path, &changed).unwrap();
        test.run_git(&["commit", "-am", "feature change"]);

        // target (main): a squash-merge of feature, then a follow-up commit
        // re-touching the same line. The follow-up makes `merge-tree`
        // conflict — the only path that reaches the patch-id fallback.
        test.run_git(&["checkout", "main"]);
        std::fs::write(&path, &changed).unwrap();
        test.run_git(&["commit", "-am", "squash-merge feature"]);
        std::fs::write(&path, changed.replace("FEATURE\n", "PADDED\n")).unwrap();
        test.run_git(&["commit", "-am", "follow-up on same line"]);

        let snapshot = repo.capture_refs().unwrap();
        let signals = compute_integration_lazy(repo, &snapshot, "feature", "main").unwrap();

        assert_eq!(
            check_integration(&signals),
            Some(IntegrationReason::PatchIdMatch),
            "squash merge must be detected via patch-id regardless of diff.* config"
        );
    }

    /// A `merge=ours` driver (or `merge.default=ours`) keeps the target's file
    /// regardless of the branch's changes, and `merge=union` keeps lines the
    /// branch deleted, so a merge that adds nothing under them does not prove
    /// the branch landed. Confirming without merge drivers rejects unlanded
    /// edits (both conflicting and non-conflicting) while still recognizing
    /// landed changes.
    #[rstest::rstest]
    #[case::ours(Some("ours"), "FEATURE\n", "l10\n", false)]
    #[case::ours_nonconflicting(Some("ours"), "FEATURE\n", "l50\n", false)]
    #[case::ours_landed(Some("ours"), "FEATURE\n", "l50\n", true)]
    #[case::union(Some("union"), "", "l10\n", false)]
    #[case::union_landed(Some("union"), "", "l50\n", true)]
    #[case::merge_default(None, "FEATURE\n", "l10\n", false)]
    fn merge_driver_does_not_hide_an_unlanded_change(
        #[case] driver: Option<&str>,
        #[case] change: &str,
        #[case] main_edit_line: &str,
        #[case] landed: bool,
    ) {
        let test = TestRepo::with_initial_commit();
        let base: String = (1..=60).map(|i| format!("l{i}\n")).collect();
        let feature = base.replace("l10\n", change);
        let write = |content: &str, message: &str| {
            std::fs::write(test.path().join("settings"), content).unwrap();
            test.run_git(&["add", "."]);
            test.run_git(&["commit", "-m", message]);
        };
        match driver {
            Some("union") => {
                std::fs::write(test.path().join(".gitattributes"), "settings merge=union\n")
                    .unwrap();
            }
            Some(name) => {
                // Store the driver in worktree-local config (which common
                // config omits), and also override `merge.text.driver` to prove
                // `-c merge.default=` does not invoke it.
                test.run_git(&["config", "extensions.worktreeConfig", "true"]);
                let key = format!("merge.{name}.driver");
                test.run_git(&["config", "--worktree", &key, "true"]);
                test.run_git(&["config", "merge.text.driver", "true"]);
                std::fs::write(
                    test.path().join(".gitattributes"),
                    format!("settings merge={name}\n"),
                )
                .unwrap();
            }
            None => {
                test.run_git(&["config", "merge.ours.driver", "true"]);
                test.run_git(&["config", "merge.default", "ours"]);
                test.run_git(&["config", "merge.text.driver", "true"]);
            }
        }
        write(&base, "Base");
        test.run_git(&["checkout", "-b", "feature"]);
        write(&feature, "Change settings");
        test.run_git(&["checkout", "main"]);
        if landed {
            write(&feature, "Change settings (#1)");
        }
        let current = if landed { &feature } else { &base };
        write(&current.replace(main_edit_line, "MAIN\n"), "Other change");

        let repo = Repository::at(test.path()).unwrap();
        let snapshot = repo.capture_refs().unwrap();
        let signals = compute_integration_lazy(&repo, &snapshot, "feature", "main").unwrap();

        assert_eq!(
            check_integration(&signals),
            landed.then_some(IntegrationReason::MergeAddsNothing)
        );
    }

    /// A fatal `git merge-tree` failure in driverless confirmation (here: a
    /// missing blob object) surfaces as a typed `CommandError`, distinct from
    /// exit 1 (conflict).
    #[test]
    fn failed_driverless_merge_is_an_error() {
        let test = TestRepo::with_initial_commit();
        let commit = |content: &str| {
            std::fs::write(test.path().join("a.txt"), content).unwrap();
            test.run_git(&["add", "."]);
            test.run_git(&["commit", "-m", content]);
        };
        commit("base");
        test.run_git(&["checkout", "-b", "feature"]);
        commit("feature");
        test.run_git(&["checkout", "main"]);
        commit("main");
        let blob = test.git_output(&["rev-parse", "feature:a.txt"]);
        let (dir, file) = blob.split_at(2);
        std::fs::remove_file(test.path().join(".git/objects").join(dir).join(file)).unwrap();

        let repo = Repository::at(test.path()).unwrap();
        let err = repo
            .driverless_merge_adds_to_target("feature", "main")
            .unwrap_err();
        assert!(
            crate::git::CommandError::find_in(&err).is_some(),
            "expected CommandError, got: {err:#}"
        );
    }

    /// When `merge-tree` conflicts and the patch-id fallback fails (here: a
    /// missing blob in an intermediate target commit), the probe falls back to
    /// not-integrated without poisoning the SHA cache.
    #[test]
    fn patch_id_error_falls_back_without_caching() {
        let test = TestRepo::with_initial_commit();
        let commit = |content: &str| {
            std::fs::write(test.path().join("a.txt"), content).unwrap();
            test.run_git(&["add", "."]);
            test.run_git(&["commit", "-m", content]);
        };
        commit("base\n");
        test.run_git(&["checkout", "-b", "feature"]);
        commit("feature\n");
        test.run_git(&["checkout", "main"]);
        commit("intermediate\n");
        let missing_blob = test.git_output(&["rev-parse", "HEAD:a.txt"]);
        commit("main\n");

        let (dir, file) = missing_blob.split_at(2);
        std::fs::remove_file(test.path().join(".git/objects").join(dir).join(file)).unwrap();

        let feature_sha = test.git_output(&["rev-parse", "feature"]);
        let main_sha = test.git_output(&["rev-parse", "main"]);
        let repo = Repository::at(test.path()).unwrap();
        let probe = repo
            .merge_integration_probe_by_sha(&feature_sha, &main_sha)
            .unwrap();
        assert_eq!(
            probe,
            MergeProbeResult {
                would_merge_add: true,
                is_patch_id_match: false,
            }
        );
        assert_eq!(
            super::super::sha_cache::integration_probe(&repo, &feature_sha, &main_sha),
            None
        );
    }

    /// `$GIT_COMMON_DIR/info/attributes` is still read under `--attr-source`.
    /// When it defines a `merge=<driver>` rule (or is unreadable), confirmation
    /// must fail closed without writing to the SHA cache so removing the local
    /// file restores accurate detection on the next run.
    #[test]
    fn info_attributes_merge_rule_fails_closed_without_poisoning_cache() {
        let test = TestRepo::with_initial_commit();
        let base: String = (1..=60).map(|i| format!("l{i}\n")).collect();
        let landed_content = base.replace("l10\n", "LANDED\n");
        let write = |content: &str, message: &str| {
            std::fs::write(test.path().join("settings"), content).unwrap();
            test.run_git(&["add", "."]);
            test.run_git(&["commit", "-m", message]);
        };
        test.run_git(&["config", "merge.ours.driver", "true"]);
        write(&base, "Base");

        test.run_git(&["checkout", "-b", "unlanded"]);
        write(&base.replace("l10\n", "UNLANDED\n"), "Unlanded change");

        test.run_git(&["checkout", "-b", "landed", "main"]);
        write(&landed_content, "Landed change");

        // Land `landed` together with an unrelated edit in one commit so the
        // clean 3-way merge adds nothing while patch-id does not match.
        test.run_git(&["checkout", "main"]);
        write(
            &landed_content.replace("l50\n", "MAIN\n"),
            "Combined landing",
        );

        let main_sha = test.git_output(&["rev-parse", "main"]);
        let unlanded_sha = test.git_output(&["rev-parse", "unlanded"]);
        let landed_sha = test.git_output(&["rev-parse", "landed"]);

        let info_attributes = test.path().join(".git/info/attributes");
        std::fs::create_dir_all(info_attributes.parent().unwrap()).unwrap();
        std::fs::write(
            &info_attributes,
            "# comment mentioning merge=ours\nsrc/merge.rs diff=rust\nsettings merge=ours\n",
        )
        .unwrap();

        let repo = Repository::at(test.path()).unwrap();
        for branch_sha in [&unlanded_sha, &landed_sha] {
            let probe = repo
                .merge_integration_probe_by_sha(branch_sha, &main_sha)
                .unwrap();
            assert!(
                probe.would_merge_add && !probe.is_patch_id_match,
                "info/attributes merge= rule must fail closed"
            );
            assert_eq!(
                super::super::sha_cache::integration_probe(&repo, branch_sha, &main_sha),
                None,
                "info/attributes fallback must not write to SHA cache"
            );
        }

        // Unreadable info/attributes (a directory) also fails closed without caching.
        std::fs::remove_file(&info_attributes).unwrap();
        std::fs::create_dir(&info_attributes).unwrap();
        let repo_unreadable = Repository::at(test.path()).unwrap();
        let probe = repo_unreadable
            .merge_integration_probe_by_sha(&landed_sha, &main_sha)
            .unwrap();
        assert!(probe.would_merge_add && !probe.is_patch_id_match);
        assert_eq!(
            super::super::sha_cache::integration_probe(&repo_unreadable, &landed_sha, &main_sha),
            None
        );

        // Once only comments and non-merge rules remain, confirmation runs,
        // detects the landed branch, and caches the result.
        std::fs::remove_dir(&info_attributes).unwrap();
        std::fs::write(
            &info_attributes,
            "# settings merge=ours\nsrc/merge.rs diff=rust\n",
        )
        .unwrap();
        let repo_comments_only = Repository::at(test.path()).unwrap();
        let landed_probe = repo_comments_only
            .merge_integration_probe_by_sha(&landed_sha, &main_sha)
            .unwrap();
        assert!(!landed_probe.would_merge_add);
        assert_eq!(
            super::super::sha_cache::integration_probe(&repo_comments_only, &landed_sha, &main_sha),
            Some(landed_probe)
        );

        // Removing info/attributes completely keeps rejecting the unlanded branch
        // and caches the result.
        std::fs::remove_file(&info_attributes).unwrap();
        let repo_removed = Repository::at(test.path()).unwrap();
        let unlanded_probe = repo_removed
            .merge_integration_probe_by_sha(&unlanded_sha, &main_sha)
            .unwrap();
        assert!(unlanded_probe.would_merge_add && !unlanded_probe.is_patch_id_match);
        assert_eq!(
            super::super::sha_cache::integration_probe(&repo_removed, &unlanded_sha, &main_sha),
            Some(unlanded_probe)
        );
    }

    /// Same-commit, strict-ancestor, and identical-tree pairs short-circuit
    /// before invoking `git merge-tree`.
    #[test]
    fn ancestor_and_same_tree_short_circuit_without_running_merge_tree() {
        let test = TestRepo::with_initial_commit();
        let write = |content: &str, message: &str| {
            std::fs::write(test.path().join("f.txt"), content).unwrap();
            test.run_git(&["add", "f.txt"]);
            test.run_git(&["commit", "-m", message]);
        };
        write("base\n", "base");
        let ancestor_sha = test.git_output(&["rev-parse", "HEAD"]);

        test.run_git(&["checkout", "-b", "same-tree"]);
        write("updated\n", "same tree commit on branch");
        let same_tree_sha = test.git_output(&["rev-parse", "HEAD"]);

        test.run_git(&["checkout", "main"]);
        write("updated\n", "same tree commit on main");
        let main_sha = test.git_output(&["rev-parse", "HEAD"]);

        assert_ne!(same_tree_sha, main_sha);
        assert_ne!(ancestor_sha, main_sha);

        let repo = Repository::at(test.path()).unwrap();
        let expected = MergeProbeResult {
            would_merge_add: false,
            is_patch_id_match: false,
        };
        for branch_sha in [&main_sha, &ancestor_sha, &same_tree_sha] {
            let probe = repo
                .merge_integration_probe_by_sha(branch_sha, &main_sha)
                .unwrap();
            assert_eq!(probe, expected);
            assert_eq!(
                super::super::sha_cache::integration_probe(&repo, branch_sha, &main_sha),
                None,
                "trivial short-circuits should not persist integration-probe entries"
            );
        }
        assert!(
            repo.cache.merge_tree.is_empty(),
            "short-circuit must not invoke merge-tree"
        );
    }

    /// Patch-ids count a submodule bump under `submodule.<name>.ignore = all`,
    /// which hides the bump from plain plumbing. The branch edits a file and
    /// bumps a submodule: a target squash that dropped the bump must not
    /// match, and one that carried it must. Each target re-touches the same
    /// line afterwards so `merge-tree` conflicts and the patch-id fallback
    /// runs.
    #[test]
    fn patch_id_counts_submodule_bump_under_submodule_ignore() {
        let test = TestRepo::new();
        let repo = &test.repo;
        let path = test.path().join("file");
        let gitlink = |sha: &str| format!("160000,{sha},sub");

        std::fs::write(
            test.path().join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n",
        )
        .unwrap();
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        test.run_git(&["add", ".gitmodules", "file"]);
        test.run_git(&["commit", "--message", "base"]);
        let base = test.git_output(&["rev-parse", "HEAD"]);
        test.run_git(&["update-index", "--add", "--cacheinfo", &gitlink(&base)]);
        test.run_git(&["commit", "--message", "add submodule"]);
        let fork = test.git_output(&["rev-parse", "HEAD"]);

        let commit_on = |branch: &str, bump: bool| {
            test.run_git(&["switch", "--create", branch, &fork]);
            std::fs::write(&path, "one\nFEATURE\nthree\n").unwrap();
            test.run_git(&["add", "file"]);
            if bump {
                test.run_git(&["update-index", "--cacheinfo", &gitlink(&fork)]);
            }
            test.run_git(&["commit", "--message", branch]);
        };
        commit_on("feature", true);
        for (target, bump) in [("dropped", false), ("carried", true)] {
            commit_on(target, bump);
            std::fs::write(&path, "one\nPADDED\nthree\n").unwrap();
            test.run_git(&["add", "file"]);
            test.run_git(&["commit", "--message", "follow-up on same line"]);
        }
        test.run_git(&["config", "submodule.sub.ignore", "all"]);

        let snapshot = repo.capture_refs().unwrap();
        let reason = |target: &str| {
            check_integration(
                &compute_integration_lazy(repo, &snapshot, "feature", target).unwrap(),
            )
        };
        assert_eq!(reason("dropped"), None);
        assert_eq!(reason("carried"), Some(IntegrationReason::PatchIdMatch));
    }

    /// Write `content` to `file`, commit it on the current branch, and return its SHA.
    fn commit_file(test: &TestRepo, file: &str, content: &str, message: &str) -> String {
        test.commit_in_worktree(test.path(), file, content, message);
        test.git_output(&["rev-parse", "HEAD"])
    }

    /// `main` and `feature` at a shared base holding files `a`, `b` and `c`,
    /// with the current branch left at `feature`.
    fn rebase_fixture() -> TestRepo {
        let test = TestRepo::new();
        for file in ["a", "b", "c"] {
            std::fs::write(test.path().join(file), format!("{file}\n")).unwrap();
        }
        test.run_git(&["add", "."]);
        test.run_git(&["commit", "--message", "base"]);
        test.run_git(&["switch", "--create", "feature"]);
        test
    }

    /// Rebase-merge `commits` onto `main` the way a forge does: replay them
    /// one by one after an unrelated `main` commit, so they land under new
    /// SHAs. Then re-edit `a` on `main`, so a branch that changed `a`
    /// conflicts with `main` and only the patch-id fallback can find it.
    fn rebase_merge_then_reedit(test: &TestRepo, commits: &[&str]) {
        test.run_git(&["switch", "main"]);
        commit_file(test, "c", "C\n", "unrelated main work");
        for commit in commits {
            test.run_git(&["cherry-pick", commit]);
        }
        commit_file(test, "a", "A2\n", "re-edit a");
    }

    fn is_merged_via_patch_id(test: &TestRepo, branch: &str, target: &str) -> bool {
        let branch = test.git_output(&["rev-parse", branch]);
        let target = test.git_output(&["rev-parse", target]);
        let merge_base = test.git_output(&["merge-base", &target, &branch]);
        test.repo
            .is_merged_via_patch_id(&merge_base, &branch, &target)
            .unwrap()
    }

    /// The Bitbucket "Rebase, fast-forward" / GitHub "Rebase and merge" case:
    /// a two-commit branch lands commit by commit under new SHAs, then `main`
    /// edits a line the branch changed. The branch isn't an ancestor,
    /// merge-tree conflicts, and no single `main` commit holds the branch's
    /// combined diff — but every branch commit has a twin.
    #[test]
    fn detects_rebase_merge_when_target_edits_same_lines() {
        let test = rebase_fixture();
        let first = commit_file(&test, "a", "A1\n", "change a");
        let second = commit_file(&test, "b", "B1\n", "change b");
        rebase_merge_then_reedit(&test, &[&first, &second]);

        let feature = test.git_output(&["rev-parse", "feature"]);
        let main = test.git_output(&["rev-parse", "main"]);
        assert!(
            test.repo
                .has_merge_conflicts_by_sha(&main, &feature)
                .unwrap(),
            "fixture must make merge-tree conflict"
        );
        assert!(is_merged_via_patch_id(&test, "feature", "main"));
        let snapshot = test.repo.capture_refs().unwrap();
        let signals = compute_integration_lazy(&test.repo, &snapshot, "feature", "main").unwrap();
        assert_eq!(
            check_integration(&signals),
            Some(IntegrationReason::PatchIdMatch)
        );

        // The branch's two commits are persisted beside main's four, so the
        // next run matches without diffing anything.
        let repo_warm = Repository::at(test.root_path()).unwrap();
        let cached = super::super::sha_cache::commit_patch_ids(&repo_warm);
        assert_eq!(cached.len(), 6);
        assert!(cached.contains_key(&first) && cached.contains_key(&second));
        let merge_base = test.git_output(&["merge-base", "main", "feature"]);
        assert!(
            repo_warm
                .is_merged_via_patch_id(&merge_base, &feature, &main)
                .unwrap()
        );
    }

    /// Every branch commit needs its own twin: a branch is kept when only
    /// some of its commits landed — partially merged, given a commit after the
    /// merge, or stacked on a branch whose commits landed while its own didn't.
    #[test]
    fn rejects_branch_with_a_commit_that_did_not_land() {
        let test = rebase_fixture();
        let first = commit_file(&test, "a", "A1\n", "change a");
        commit_file(&test, "b", "B1\n", "change b");
        rebase_merge_then_reedit(&test, &[&first]);
        assert!(!is_merged_via_patch_id(&test, "feature", "main"));
    }

    /// The match is a multiset: each `main` commit vouches for one branch
    /// commit. Branch `[a, +X, -X, +X]` against `main` `[a, +X, -X]` has no
    /// single-commit squash match and one `+X` without a twin; a second `+X`
    /// on `main` supplies it.
    #[test]
    fn twin_counts_as_one_match() {
        let test = rebase_fixture();
        let first = commit_file(&test, "a", "A1\n", "change a");
        let add = commit_file(&test, "b", "b\nX\n", "add X");
        let remove = commit_file(&test, "b", "b\n", "remove X");
        let add_again = commit_file(&test, "b", "b\nX\n", "add X again");
        rebase_merge_then_reedit(&test, &[&first, &add, &remove]);
        assert!(!is_merged_via_patch_id(&test, "feature", "main"));

        test.run_git(&["cherry-pick", &add_again]);
        assert!(is_merged_via_patch_id(&test, "feature", "main"));
    }

    /// A merge on the branch refuses the check even though every non-merge
    /// commit landed: `diff-tree` emits no patch for a merge, so a conflict
    /// resolution's content would go unchecked.
    #[test]
    fn rejects_branch_with_merge_commit() {
        let test = rebase_fixture();
        let first = commit_file(&test, "a", "A1\n", "change a");
        test.run_git(&["switch", "main"]);
        commit_file(&test, "c", "C0\n", "main work merged into feature");
        test.run_git(&["switch", "feature"]);
        test.run_git(&["merge", "--no-edit", "main"]);
        let second = commit_file(&test, "b", "B1\n", "change b");
        rebase_merge_then_reedit(&test, &[&first, &second]);
        assert!(!is_merged_via_patch_id(&test, "feature", "main"));
    }

    /// An empty commit yields no patch-id, so nothing can vouch for it.
    #[test]
    fn rejects_branch_with_empty_commit() {
        let test = rebase_fixture();
        let first = commit_file(&test, "a", "A1\n", "change a");
        let second = commit_file(&test, "b", "B1\n", "change b");
        test.run_git(&["commit", "--allow-empty", "--message", "empty"]);
        rebase_merge_then_reedit(&test, &[&first, &second]);
        assert!(!is_merged_via_patch_id(&test, "feature", "main"));
    }

    /// Reverting the landed commits, with no later edit to those lines,
    /// leaves merge-tree clean: merging the branch would re-add its changes, so
    /// the branch is kept even though each of its commits has a twin. The
    /// patch-id fallback only runs when merge-tree conflicts.
    #[test]
    fn keeps_rebase_merged_branch_whose_commits_were_reverted() {
        let test = rebase_fixture();
        let first = commit_file(&test, "a", "A1\n", "change a");
        let second = commit_file(&test, "b", "B1\n", "change b");
        test.run_git(&["switch", "main"]);
        commit_file(&test, "c", "C\n", "unrelated main work");
        test.run_git(&["cherry-pick", &first, &second]);
        test.run_git(&["revert", "--no-edit", "HEAD", "HEAD~1"]);
        assert!(is_merged_via_patch_id(&test, "feature", "main"));

        let snapshot = test.repo.capture_refs().unwrap();
        let signals = compute_integration_lazy(&test.repo, &snapshot, "feature", "main").unwrap();
        assert_eq!(signals.would_merge_add, Some(true));
        assert_eq!(check_integration(&signals), None);
    }
}

#[cfg(test)]
mod merge_tree_error_tests {
    use super::*;
    use crate::testing::TestRepo;

    /// A hard `git merge-tree` failure (here: a fatal config error, exit
    /// 128) must surface as a typed `CommandError`, distinct from exit 1,
    /// which means "merged with conflicts".
    #[test]
    fn hard_failure_is_command_error() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        std::fs::write(test.root_path().join(".git/config"), "[bad\n").unwrap();

        let err = repo
            .compute_merge_tree_outcome("HEAD", "HEAD", None)
            .unwrap_err();
        let cmd_err =
            crate::git::CommandError::find_in(&err).expect("error should carry a CommandError");
        assert_eq!(
            cmd_err.command_string(),
            "git merge-tree --write-tree HEAD HEAD"
        );
    }

    /// The dirty-worktree conflict probe commits the working tree with
    /// `commit-tree`, which needs an identity. A repo with none (no
    /// `user.name`/`user.email`, auto-detection disabled) must still get an
    /// answer rather than a failed `wt list` task.
    #[test]
    fn working_tree_conflict_probe_needs_no_user_identity() {
        let test = TestRepo::with_initial_commit();
        let root = test.root_path();
        std::fs::write(root.join("f.txt"), "a\n").unwrap();
        test.run_git(&["add", "f.txt"]);
        test.run_git(&["commit", "-m", "base"]);
        let head_sha = test.git_output(&["rev-parse", "HEAD"]);
        std::fs::write(root.join("f.txt"), "b\n").unwrap();
        test.run_git(&["add", "f.txt"]);
        let tree_sha = test.git_output(&["write-tree"]);

        test.run_git(&["config", "--unset-all", "user.name"]);
        test.run_git(&["config", "--unset-all", "user.email"]);
        test.run_git(&["config", "user.useConfigOnly", "true"]);

        let repo = Repository::at(root).unwrap();
        let conflicts = repo
            .has_merge_conflicts_by_tree_with_base_sha(&head_sha, &head_sha, &tree_sha)
            .unwrap();
        assert!(!conflicts);
    }

    /// A dirty worktree on a branch with no history in common with the base
    /// can't be merged, which counts as a conflict rather than an error.
    #[test]
    fn working_tree_conflict_probe_on_unrelated_history_conflicts() {
        let test = TestRepo::with_initial_commit();
        let main_sha = test.git_output(&["rev-parse", "HEAD"]);
        test.run_git(&["checkout", "--orphan", "orphan"]);
        std::fs::write(test.root_path().join("o.txt"), "o\n").unwrap();
        test.run_git(&["add", "o.txt"]);
        test.run_git(&["commit", "-m", "orphan"]);
        let orphan_sha = test.git_output(&["rev-parse", "HEAD"]);
        std::fs::write(test.root_path().join("o.txt"), "dirty\n").unwrap();
        test.run_git(&["add", "o.txt"]);
        let tree_sha = test.git_output(&["write-tree"]);

        let repo = Repository::at(test.root_path()).unwrap();
        assert!(
            repo.has_merge_conflicts_by_tree_with_base_sha(&main_sha, &orphan_sha, &tree_sha)
                .unwrap()
        );
    }
}

#[cfg(test)]
mod has_added_changes_error_tests {
    use super::*;
    use crate::testing::TestRepo;

    /// A `git diff-tree` failure (here: the branch's tree object is missing)
    /// must surface as a typed `CommandError`, not read as "no added changes",
    /// which would let `wt remove` delete the branch.
    #[test]
    fn diff_tree_failure_is_command_error() {
        let test = TestRepo::with_initial_commit();
        let target_sha = test.git_output(&["rev-parse", "HEAD"]);
        std::fs::write(test.root_path().join("added.txt"), "added\n").unwrap();
        test.run_git(&["add", "added.txt"]);
        test.run_git(&["commit", "--message", "add file"]);
        let branch_sha = test.git_output(&["rev-parse", "HEAD"]);
        let tree = test.git_output(&["rev-parse", "HEAD^{tree}"]);
        let (dir, file) = tree.split_at(2);
        std::fs::remove_file(test.root_path().join(".git/objects").join(dir).join(file)).unwrap();
        let repo = Repository::at(test.root_path()).unwrap();

        let err = repo
            .has_added_changes_by_sha(&branch_sha, &target_sha)
            .unwrap_err();
        let cmd_err =
            crate::git::CommandError::find_in(&err).expect("error should carry a CommandError");
        assert!(
            cmd_err
                .command_string()
                .starts_with("git diff-tree --ignore-submodules=none --quiet"),
            "{err:#}"
        );
    }
}

#[cfg(test)]
mod merge_tree_cache_tests {
    use super::*;
    use crate::testing::TestRepo;

    /// The conflict probe ([`Repository::has_merge_conflicts_by_sha`], driving
    /// the `WouldConflict` column) and the integration probe
    /// ([`Repository::merge_integration_probe_by_sha`], driving the
    /// integration column) both run `git merge-tree --write-tree <target>
    /// <branch>` for the same row but extract different answers — the conflict
    /// bit versus the resulting tree. They must key the in-memory cache
    /// identically, in `(target, branch)` order, so the subprocess fires once
    /// per row rather than once per probe. An argument-order regression on
    /// either call site would split this into two entries (two spawns); this
    /// pins it at one.
    #[test]
    fn conflict_and_integration_probes_share_one_merge_tree_spawn() {
        let test = TestRepo::with_initial_commit();

        // feature: diverged from main on a different file (clean-mergeable,
        // non-fast-forward, not integrated) so both probes run merge-tree.
        test.run_git(&["checkout", "-b", "feature"]);
        std::fs::write(test.root_path().join("new.txt"), "content\n").unwrap();
        test.run_git(&["add", "new.txt"]);
        test.run_git(&["commit", "-m", "feature"]);
        test.run_git(&["checkout", "main"]);
        std::fs::write(test.root_path().join("main-only.txt"), "main\n").unwrap();
        test.run_git(&["add", "main-only.txt"]);
        test.run_git(&["commit", "-m", "main"]);

        let main_sha = test.git_output(&["rev-parse", "main"]);
        let feature_sha = test.git_output(&["rev-parse", "feature"]);

        let repo = Repository::at(test.root_path()).unwrap();

        // Conflict probe: a clean merge has no conflicts.
        assert!(
            !repo
                .has_merge_conflicts_by_sha(&main_sha, &feature_sha)
                .unwrap()
        );
        // Integration probe: merging adds new.txt, so it would change main —
        // not yet integrated, and no patch-id fallback (merge was clean).
        let probe = repo
            .merge_integration_probe_by_sha(&feature_sha, &main_sha)
            .unwrap();
        assert!(probe.would_merge_add);
        assert!(!probe.is_patch_id_match);

        // Both probes resolved through a single shared merge-tree entry, keyed
        // (target, branch) = (main, feature).
        assert_eq!(
            repo.cache.merge_tree.len(),
            1,
            "conflict + integration probes must share one merge-tree cache entry"
        );
        assert!(
            repo.cache.merge_tree.contains_key(&(main_sha, feature_sha)),
            "the shared entry must be keyed (target, branch)"
        );
    }

    /// A merge-tree probe mid-merge-driver must not be signalled when the
    /// picker cancels background work: git removes the driver's
    /// `.merge_file_*` temp files only on a normal return, so a SIGTERM strands
    /// them in the worktree (#4273). The driver records its parent — the
    /// running `git merge-tree` — so the test can check that PID isn't
    /// registered for cancellation while the driver runs.
    #[cfg(unix)]
    #[test]
    fn merge_tree_probe_is_not_signalled_on_cancel() {
        let test = TestRepo::with_initial_commit();
        let root = test.root_path().to_path_buf();
        std::fs::write(root.join("f.txt"), "a\nb\nc\n").unwrap();
        test.run_git(&["add", "f.txt"]);
        test.run_git(&["commit", "-m", "base"]);
        test.run_git(&["checkout", "-b", "feature"]);
        std::fs::write(root.join("f.txt"), "a\nFEAT\nc\n").unwrap();
        test.run_git(&["commit", "-am", "feature"]);
        test.run_git(&["checkout", "main"]);
        std::fs::write(root.join("f.txt"), "a\nMAIN\nc\n").unwrap();
        test.run_git(&["commit", "-am", "main"]);
        let main_sha = test.git_output(&["rev-parse", "main"]);
        let feature_sha = test.git_output(&["rev-parse", "feature"]);

        let dir = crate::testing::test_tempdir();
        let marker = dir.path().join("driver-parent");
        let release = dir.path().join("release");
        let driver = format!(
            "echo $PPID > '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; exit 1",
            marker.display(),
            release.display()
        );
        test.run_git(&["config", "merge.slow.driver", &driver]);
        let git_dir = test.git_output(&["rev-parse", "--absolute-git-dir"]);
        std::fs::create_dir_all(std::path::Path::new(&git_dir).join("info")).unwrap();
        std::fs::write(
            std::path::Path::new(&git_dir).join("info/attributes"),
            "* merge=slow\n",
        )
        .unwrap();

        let repo = Repository::at(&root).unwrap();
        std::thread::scope(|s| {
            let probe = s.spawn(|| repo.merge_tree_outcome(&main_sha, &feature_sha));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let pid = loop {
                if let Some(pid) = std::fs::read_to_string(&marker)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                {
                    break pid;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "merge driver never ran"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            let cancellable = crate::shell_exec::is_cancellable_pid(pid);
            std::fs::write(&release, "").unwrap();
            let outcome = probe.join().unwrap().unwrap();
            assert!(
                !cancellable,
                "a running merge-tree must not be a cancellation target"
            );
            assert!(matches!(outcome, MergeTreeOutcome::Conflict));
        });
    }
}

#[cfg(test)]
mod read_only_object_store_tests {
    use super::*;
    use crate::testing::TestRepo;

    /// A cleanly-mergeable but diverged topology: `main` and `feature` touch
    /// different files off a shared base, so `merge-tree --write-tree` must
    /// write a genuinely new tree (not a fast-forward that reuses an existing
    /// one). Returns `(main_sha, feature_sha)`.
    fn diverged_repo() -> (TestRepo, String, String) {
        let test = TestRepo::with_initial_commit();
        test.run_git(&["checkout", "-b", "feature"]);
        std::fs::write(test.root_path().join("feature.txt"), "feature\n").unwrap();
        test.run_git(&["add", "feature.txt"]);
        test.run_git(&["commit", "-m", "feature"]);
        test.run_git(&["checkout", "main"]);
        std::fs::write(test.root_path().join("main.txt"), "main\n").unwrap();
        test.run_git(&["add", "main.txt"]);
        test.run_git(&["commit", "-m", "main"]);
        let main_sha = test.git_output(&["rev-parse", "main"]);
        let feature_sha = test.git_output(&["rev-parse", "feature"]);
        (test, main_sha, feature_sha)
    }

    #[cfg(unix)]
    #[test]
    fn redirected_objects_resolve_a_repo_path_containing_a_colon() {
        let parent = crate::testing::test_tempdir();
        let test = TestRepo::at(&parent.path().join("repo:with-colon"));
        test.commit("Initial commit");

        let redirected = test.repo.redirect_objects_for_observation().unwrap();
        assert!(
            redirected
                .run_command_check(&["cat-file", "-e", "HEAD"])
                .unwrap(),
            "the real object database must remain readable through the redirect"
        );
    }

    #[cfg(unix)]
    #[test]
    fn redirected_objects_resolve_a_repo_path_containing_a_newline() {
        let parent = crate::testing::test_tempdir();
        let test = TestRepo::at(&parent.path().join("repo\nwith-newline"));
        test.commit("Initial commit");

        let redirected = test.repo.redirect_objects_for_observation().unwrap();
        assert!(
            redirected
                .run_command_check(&["cat-file", "-e", "HEAD"])
                .unwrap(),
            "the real object database must remain readable through the redirect"
        );
    }

    #[test]
    fn redirected_object_directory_is_removed_on_drop() {
        let test = TestRepo::with_initial_commit();
        let redirected = test.repo.redirect_objects_for_observation().unwrap();
        let directory = redirected
            .object_store_environment()
            .unwrap()
            .0
            .to_path_buf();
        assert!(directory.is_dir());

        drop(redirected);

        assert!(!directory.exists());
    }

    /// The safety property behind scoping the redirect to observational
    /// commands: a redirected merge tree is computed correctly but written only
    /// to the throwaway store, so it is *not* in the real object database. A
    /// mutating command that redirected would therefore lose its commit — which
    /// is why mutating commands keep the persistent path and fail loudly on a
    /// read-only store instead.
    #[test]
    fn redirected_object_writes_stay_out_of_the_real_database() {
        let (test, main_sha, feature_sha) = diverged_repo();
        let merge_tree = |repo: &Repository| {
            repo.run_command(&["merge-tree", "--write-tree", &main_sha, &feature_sha])
                .unwrap()
                .lines()
                .next()
                .unwrap()
                .trim()
                .to_string()
        };

        // Redirected clone: the merge tree lands in the temporary store only.
        let redirected = Repository::at(test.root_path())
            .unwrap()
            .redirect_objects_for_observation()
            .unwrap();
        let ephemeral_tree = merge_tree(&redirected);

        // A separate, non-redirected repository reads the real database
        // directly; the redirected tree is absent there.
        let real = Repository::at(test.root_path()).unwrap();
        assert!(
            !real
                .run_command_check(&["cat-file", "-e", &ephemeral_tree])
                .unwrap(),
            "a redirected merge tree must not be written to the real object database"
        );

        // The persistent path yields the same content-addressed tree, this time
        // materialized in the real database.
        let persistent_tree = merge_tree(&real);
        assert_eq!(persistent_tree, ephemeral_tree);
        assert!(
            real.run_command_check(&["cat-file", "-e", &persistent_tree])
                .unwrap(),
            "the persistent path must materialize its merge tree in the real database"
        );
    }
}
