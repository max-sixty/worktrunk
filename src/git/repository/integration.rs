//! Integration detection operations for Repository.
//!
//! Methods for determining if a branch has been integrated into the target
//! (same commit, ancestor, trees match, etc.).

use std::collections::{HashMap, HashSet};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use super::{RefSnapshot, Repository};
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
/// when merge-tree conflicts.
///
/// Persisted in the `merge-add-probe` cache. No field has `#[serde(default)]`:
/// an entry written before a field existed fails to deserialize and reads as a
/// miss, so a new check recomputes old cached negatives instead of trusting
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeProbeResult {
    /// Whether merging the branch into target would change the target's tree.
    /// Always `true` when merge-tree conflicts (conservative).
    pub would_merge_add: bool,
    /// Whether patch-id matching found the branch's squashed diff in a target commit.
    /// Only `true` when merge-tree conflicted AND patch-id found a match.
    pub is_patch_id_match: bool,
    /// Whether every commit on the branch has a distinct target commit with the
    /// same patch-id (a rebase merge). Only `true` when merge-tree conflicted.
    pub is_commits_match: bool,
}

/// What the patch-id fallback found for one branch against one target. See
/// [`Repository::patch_id_integration`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PatchIdIntegration {
    /// The branch's combined diff matches a single target commit (a squash merge).
    squash: bool,
    /// Every branch commit matches a distinct target commit (a rebase merge).
    commits: bool,
}

/// A commit with its author identity, `<author time>\t<author email>`, from
/// [`Repository::authored_commits`].
///
/// A rebase, a cherry-pick and a forge's rebase merge all keep the author, so
/// a landed commit shares its original's identity. That makes the identity a
/// cheap filter for which target commits to diff, never evidence of a match:
/// an amended commit keeps it too.
struct AuthoredCommit {
    sha: String,
    author: String,
}

/// The target commits worth diffing for the per-commit patch-id check past
/// [`PATCH_ID_SCAN_MAX_COMMITS`]: those sharing an author identity with a
/// branch commit. `None` when some branch commit's identity is absent from
/// the target, so no target commit can be its rebased copy, or when more than
/// [`PATCH_ID_SCAN_MAX_COMMITS`] commits qualify.
fn same_author_candidates<'a>(
    own: &[AuthoredCommit],
    target: &'a [AuthoredCommit],
) -> Option<Vec<&'a str>> {
    let authors: HashSet<&str> = own.iter().map(|c| c.author.as_str()).collect();
    let landed: HashSet<&str> = target.iter().map(|c| c.author.as_str()).collect();
    if !authors.is_subset(&landed) {
        return None;
    }
    let candidates: Vec<&str> = target
        .iter()
        .filter(|c| authors.contains(c.author.as_str()))
        .map(|c| c.sha.as_str())
        .collect();
    (candidates.len() <= PATCH_ID_SCAN_MAX_COMMITS).then_some(candidates)
}

/// How many target commits the patch-id fallback is willing to diff.
///
/// [`Repository::patch_id_integration`] runs `git diff-tree --stdin -p | git
/// patch-id` over target commits — one patch per commit. Within this many
/// commits since the merge base, it diffs all of them, as the squash check
/// needs. Past it, the squash check gives up, and the per-commit check diffs
/// only the target commits sharing an author identity with a branch commit,
/// at most this many. The range itself is unbounded: on a fast-moving repo an
/// old branch can sit tens of thousands of commits behind the tip, and
/// diffing all of it would dominate `wt list`, `wt remove`, and
/// `wt step prune` (the latter goes visibly silent waiting for it).
///
/// `500` is conservative because count is only a rough proxy for cost — the
/// per-commit work scales with `changed_files × changed_lines`, so a few
/// hundred lockfile-bump or large-refactor squashes can be slower than a few
/// thousand tiny commits. Working back from "keep one check under a few
/// seconds" on a heavy monorepo (~50-100 KB patches), 500 holds. On a typical
/// repo (~5-20 KB patches), 500 is well under a second. Branches squash-merged
/// within a normal review-and-cleanup cycle sit well inside this.
///
/// # Limitation
///
/// A branch that was squash-merged but whose merge point now sits more than
/// `PATCH_ID_SCAN_MAX_COMMITS` commits behind the default-branch tip is
/// reported as *not* integrated, as is a rebase-merged one that far behind
/// whose landed commits lost their author time, or one more than
/// [`PATCH_ID_WALK_MAX_COMMITS`] behind. This is the safe direction — the
/// branch is kept rather than wrongly deleted — and `wt remove -D` still
/// removes it. The fallback also only runs when `git merge-tree` itself
/// conflicts (the same files were modified again after the merge), so the
/// affected set is already narrow. There is no config knob; bump this
/// constant if the trade-off needs tuning.
const PATCH_ID_SCAN_MAX_COMMITS: usize = 500;

/// How many target commits the patch-id fallback walks before giving up on a
/// branch altogether.
///
/// The walk reads commit headers only: it counts `merge_base..target` against
/// [`PATCH_ID_SCAN_MAX_COMMITS`] and lists each commit's author identity for
/// [`same_author_candidates`]. Git walks the whole range either way, as for
/// the `git rev-list --count` this walk replaced; the cap bounds the headers
/// formatted and the candidates scanned. `10_000` keeps that well under a
/// second on a large repo.
const PATCH_ID_WALK_MAX_COMMITS: usize = 10_000;

/// Outcome of `git merge-tree --write-tree`, classified by exit code.
///
/// Exit 0 → `Clean` carrying the resulting tree SHA; exit 1 → `Conflict`;
/// anything else is an error (the helper bails). Both merge-tree callers
/// share this dispatch; they differ only in what they do with a clean tree.
/// `Clone` + `Debug` so the outcome can be memoized in
/// [`RepoCache::merge_tree`](super::RepoCache::merge_tree).
#[derive(Debug, Clone)]
pub(in crate::git) enum MergeTreeOutcome {
    Clean { tree: String },
    Conflict,
}

impl Repository {
    /// Check if `base_sha` is an ancestor of `head_sha`, taking commit SHAs
    /// directly. Hits the persistent SHA-keyed cache without resolving any
    /// ref names.
    ///
    /// Callers that hold SHAs (e.g., from a `RefSnapshot` or a
    /// `BranchRef.commit_sha`) should prefer this form.
    pub fn is_ancestor_by_sha(&self, base_sha: &str, head_sha: &str) -> anyhow::Result<bool> {
        if let Some(cached) = super::sha_cache::is_ancestor(self, base_sha, head_sha) {
            return Ok(cached);
        }

        let result =
            self.run_command_check(&["merge-base", "--is-ancestor", base_sha, head_sha])?;
        super::sha_cache::put_is_ancestor(self, base_sha, head_sha, result);
        Ok(result)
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
        if let Some(cached) = super::sha_cache::has_added_changes(self, branch_sha, target_sha) {
            return Ok(cached);
        }

        // Orphan branches have no common ancestor, so all their changes are unique
        let Some(merge_base) = self.merge_base(target_sha, branch_sha)? else {
            super::sha_cache::put_has_added_changes(self, branch_sha, target_sha, true);
            return Ok(true);
        };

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
        super::sha_cache::put_has_added_changes(self, branch_sha, target_sha, result);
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
        if let Some(cached) = super::sha_cache::merge_conflicts(self, base_sha, head_sha) {
            return Ok(cached);
        }

        self.run_merge_tree(base_sha, head_sha, base_sha, head_sha)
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
        let cache_head = format!("{branch_head_sha}+{tree_sha}");
        if let Some(cached) = super::sha_cache::merge_conflicts(self, base_sha, &cache_head) {
            return Ok(cached);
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
        let head_commit = head_commit.trim();

        self.run_merge_tree(base_sha, head_commit, base_sha, &cache_head)
    }

    /// Run `git merge-tree --write-tree <a> <b>`, memoizing the outcome in the
    /// in-memory [`RepoCache::merge_tree`](super::RepoCache::merge_tree) cache.
    ///
    /// `git merge-tree` is the costliest operation in `wt list`, and three
    /// callers ask it the same question per row: [`Self::run_merge_tree`]
    /// wants the conflict bit (for the `WouldConflict` column),
    /// [`Self::would_merge_add_to_target`] wants the resulting tree (for the
    /// integration column), and [`Self::merge_add_diff_stats_by_sha`] diffs
    /// that tree against the target (for the `^…±` column) — all run
    /// `merge-tree --write-tree <target> <branch>`. Their persistent caches
    /// (`merge-tree-conflicts`, `merge-add-probe`, `merge-add-stats`) are
    /// keyed separately, so on a cold run none sees the others and the
    /// subprocess would fire once per caller. The shared entry lock collapses
    /// them — and any cross-row repeat of the same pair — to a single spawn,
    /// mirroring [`Self::merge_base_by_sha`].
    pub(super) fn merge_tree_outcome(&self, a: &str, b: &str) -> anyhow::Result<MergeTreeOutcome> {
        use dashmap::mapref::entry::Entry;

        // Keyed in call order, not normalized: every dedup call site passes
        // `(target, branch)`, so they already share a key, and the cached
        // outcome (a conflict flag, or the order-independent clean-merge tree)
        // doesn't depend on argument order — a symmetric key would buy nothing.
        match self.cache.merge_tree.entry((a.to_string(), b.to_string())) {
            Entry::Occupied(e) => Ok(e.get().clone()),
            Entry::Vacant(e) => {
                let outcome = self.compute_merge_tree_outcome(a, b)?;
                Ok(e.insert(outcome).clone())
            }
        }
    }

    /// Compute a fresh `git merge-tree --write-tree <a> <b>` outcome, classified
    /// by exit code. Exit 1 → [`MergeTreeOutcome::Conflict`]; anything other
    /// than success is an error; exit 0 → [`MergeTreeOutcome::Clean`] with the
    /// resulting tree SHA (first line of stdout).
    fn compute_merge_tree_outcome(&self, a: &str, b: &str) -> anyhow::Result<MergeTreeOutcome> {
        // Exit codes: 0 = clean merge, 1 = conflicts (git also uses 1 for
        // unresolvable args — callers pass pre-resolved commit SHAs, see
        // `run_merge_tree`), anything else = error (corrupt repo, bad usage)
        let args = ["merge-tree", "--write-tree", a, b];
        // Not signalled on picker exit: a merge driver interrupted mid-run
        // strands `.merge_file_*` temp files in the worktree (#4273).
        let output = self
            .with_object_store_env(
                Cmd::new("git")
                    .args(args)
                    .current_dir(&self.discovery_path)
                    .context(self.logging_context())
                    .finish_once_started(),
            )
            .run()
            .with_context(|| format!("Failed to execute: git {}", args.join(" ")))?;

        if output.status.code() == Some(1) {
            return Ok(MergeTreeOutcome::Conflict);
        }
        if !output.status.success() {
            return Err(crate::git::CommandError::from_failed_output("git", &args, &output).into());
        }

        // Clean merge — first line of stdout is the resulting tree SHA.
        let stdout = String::from_utf8_lossy(&output.stdout);
        let tree = stdout.lines().next().unwrap_or("").trim().to_string();
        Ok(MergeTreeOutcome::Clean { tree })
    }

    /// Run merge-tree and cache the result.
    ///
    /// `base_sha` and `head_sha` are passed to `git merge-tree` (must be
    /// commit SHAs). `cache_base` and `cache_head` are used as the
    /// sha_cache key pair.
    fn run_merge_tree(
        &self,
        base_sha: &str,
        head_sha: &str,
        cache_base: &str,
        cache_head: &str,
    ) -> anyhow::Result<bool> {
        // Unrelated histories (no common ancestor) can't be merged — that's a conflict.
        if self.merge_base(base_sha, head_sha)?.is_none() {
            super::sha_cache::put_merge_conflicts(self, cache_base, cache_head, true);
            return Ok(true);
        }

        let conflicts = matches!(
            self.merge_tree_outcome(base_sha, head_sha)?,
            MergeTreeOutcome::Conflict
        );
        super::sha_cache::put_merge_conflicts(self, cache_base, cache_head, conflicts);
        Ok(conflicts)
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
            MergeTreeOutcome::Clean { tree } => {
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

    /// Detect squash and rebase merges via patch-id matching.
    ///
    /// Two checks share one `diff-tree --stdin -p | patch-id` pass over the
    /// target's commits since the merge base:
    ///
    /// - **Squash** ([`IntegrationReason::PatchIdMatch`]): the combined diff of
    ///   the whole branch (`diff-tree -p merge-base branch`) has the same
    ///   patch-id as a single target commit.
    /// - **Commits** ([`IntegrationReason::CommitsMatch`]): every commit of the
    ///   branch has the same patch-id as a target commit — a rebase merge
    ///   (GitHub "Rebase and merge", Bitbucket "Rebase, fast-forward") or
    ///   cherry-picks, which land the branch's commits under new SHAs. The match
    ///   is a multiset: each target commit vouches for one branch commit, so a
    ///   branch that repeats a patch needs the target to repeat it too. A branch
    ///   with a commit that yields no patch-id never matches: an empty commit,
    ///   or a merge, for which `diff-tree --stdin` emits no patch (its conflict
    ///   resolution could hold content that no patch-id covers).
    ///
    /// Both sides of each comparison generate their diffs with `git diff-tree`
    /// (plumbing), so the patch-ids are immune to the user's `diff.*` git
    /// config — see [`Self::patch_ids_from`].
    ///
    /// Only runs when `merge-tree` conflicts (both sides modified the same files),
    /// since `MergeAddsNothing` handles the non-conflict case. Cost scales with the
    /// number of target commits diffed (`git diff-tree`): past
    /// [`PATCH_ID_SCAN_MAX_COMMITS`] commits since the merge base, the squash
    /// check gives up and the per-commit check diffs only the target commits
    /// sharing an author identity with a branch commit; past
    /// [`PATCH_ID_WALK_MAX_COMMITS`], both give up.
    ///
    /// Returns neither match when the target history is too deep to scan
    /// (conservative). A failing git command propagates as `Err`; the caller
    /// treats that as no match.
    fn patch_id_integration(
        &self,
        branch: &str,
        target: &str,
    ) -> anyhow::Result<PatchIdIntegration> {
        let Some(merge_base) = self.merge_base(target, branch)? else {
            return Ok(PatchIdIntegration::default());
        };

        // Bound the target-side history walk. The patch-id scan diffs commits
        // landed on the default branch since this branch diverged; on a
        // fast-moving repo with an old branch that is tens of thousands of
        // commits, turning one integration check into seconds (or tens of
        // seconds) of work — visible as `wt step prune` / `wt list` going
        // silent. A header-only walk (no diffs) counts the range and reads
        // each commit's author identity; bail above the walk cap. See the
        // limitation note on [`PATCH_ID_SCAN_MAX_COMMITS`].
        let target_commits = self.authored_commits(
            &format!("{merge_base}..{target}"),
            PATCH_ID_WALK_MAX_COMMITS + 1,
        )?;
        if target_commits.len() > PATCH_ID_WALK_MAX_COMMITS {
            tracing::debug!(
                merge_base = %merge_base,
                target = %target,
                "skipping patch-id checks: {merge_base}..{target} exceeds {PATCH_ID_WALK_MAX_COMMITS} commits"
            );
            return Ok(PatchIdIntegration::default());
        }
        let branch_commits = self.patch_id_branch_commits(
            &merge_base,
            branch,
            target_commits.len().min(PATCH_ID_SCAN_MAX_COMMITS),
        )?;

        // Which target commits to diff: all of them within the scan cap, as
        // the squash check needs. Past it the squash check gives up, and the
        // per-commit check diffs only the target commits that share an author
        // identity with a branch commit.
        let full_scan = target_commits.len() <= PATCH_ID_SCAN_MAX_COMMITS;
        let candidates: Vec<&str> = if full_scan {
            target_commits.iter().map(|c| c.sha.as_str()).collect()
        } else if let Some(candidates) = branch_commits
            .as_deref()
            .and_then(|own| same_author_candidates(own, &target_commits))
        {
            candidates
        } else {
            return Ok(PatchIdIntegration::default());
        };

        // Compute the squashed patch-id (combined diff of all branch changes).
        let squash_pids = if full_scan {
            self.patch_ids_from(
                &PlumbingDiff::Tree.args(&["--patch", &merge_base, branch, "--"]),
                None,
            )?
        } else {
            String::new()
        };
        let squash_pid = squash_pids.split_whitespace().next();

        // Get the candidates' patch-ids in one pass. The diffs are generated
        // by `git diff-tree` — plumbing, like the branch side — never
        // `git log -p` (porcelain). Both sides must use the same generator:
        // `git patch-id --verbatim` hashes context lines, and `log -p` honors
        // `diff.context` / `diff.algorithm` from the user's git config while
        // `diff-tree` ignores them, so a mismatched pair never agrees on a
        // byte-identical change. `diff-tree --stdin` reads the commit list on
        // stdin and emits one diff per commit.
        //
        // The branch's own commits ride the same pipe, after the target's, so
        // the per-commit check spawns no process of its own.
        let own: HashSet<&str> = branch_commits
            .iter()
            .flatten()
            .map(|c| c.sha.as_str())
            .collect();
        let own_in_order = branch_commits.iter().flatten().map(|c| c.sha.as_str());
        let mut to_diff = String::new();
        for commit in candidates.iter().copied().chain(own_in_order) {
            to_diff.push_str(commit);
            to_diff.push('\n');
        }
        let pids = self.patch_ids_from(
            &PlumbingDiff::Tree.args(&["--stdin", "--patch"]),
            Some(to_diff.into_bytes()),
        )?;

        // `patch-id` prints `<patch-id> <commit>` for each commit with a
        // non-empty diff, and the commit names which side a line is from. Only
        // a branch with merges can share a commit with `merge_base..target`,
        // and its merge commits, having no patch-id, fail the check anyway.
        let mut target_pids: HashMap<&str, usize> = HashMap::new();
        let mut branch_pids: HashMap<&str, &str> = HashMap::new();
        for line in pids.lines() {
            let mut fields = line.split_whitespace();
            let (Some(pid), Some(commit)) = (fields.next(), fields.next()) else {
                continue;
            };
            if own.contains(commit) {
                branch_pids.insert(commit, pid);
            } else {
                *target_pids.entry(pid).or_default() += 1;
            }
        }

        let squash = squash_pid.is_some_and(|pid| target_pids.contains_key(pid));
        let commits = branch_commits.as_deref().is_some_and(|own_commits| {
            own_commits.iter().all(|commit| {
                // Each target commit vouches for one branch commit. A branch
                // commit without a patch-id (an empty commit) has no twin.
                let twins = branch_pids
                    .get(commit.sha.as_str())
                    .and_then(|pid| target_pids.get_mut(pid));
                match twins {
                    Some(remaining) if *remaining > 0 => {
                        *remaining -= 1;
                        true
                    }
                    _ => false,
                }
            })
        });
        Ok(PatchIdIntegration { squash, commits })
    }

    /// The branch's own commits (`merge_base..branch`) for the per-commit
    /// patch-id check, or `None` when it has none or more than `limit`: more
    /// than the target has since the merge base can't each have a distinct
    /// twin, and more than [`PATCH_ID_SCAN_MAX_COMMITS`] would cost too much
    /// to diff.
    fn patch_id_branch_commits(
        &self,
        merge_base: &str,
        branch: &str,
        limit: usize,
    ) -> anyhow::Result<Option<Vec<AuthoredCommit>>> {
        // One commit past the limit is enough to tell that it is exceeded.
        let commits = self.authored_commits(&format!("{merge_base}..{branch}"), limit + 1)?;
        if commits.is_empty() || commits.len() > limit {
            return Ok(None);
        }
        Ok(Some(commits))
    }

    /// Walk `range` newest first, reading commit headers only (no diffs), and
    /// return at most `max_count` commits with their author identities.
    fn authored_commits(
        &self,
        range: &str,
        max_count: usize,
    ) -> anyhow::Result<Vec<AuthoredCommit>> {
        let output = self.run_command(&[
            "rev-list",
            &format!("--max-count={max_count}"),
            "--no-commit-header",
            "--format=%H%x09%at%x09%ae",
            range,
        ])?;
        Ok(output
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                // The SHA leads the line, so a malformed identity can only
                // cost a candidate, never drop a commit.
                let (sha, author) = line.split_once('\t').unwrap_or((line, ""));
                AuthoredCommit {
                    sha: sha.to_string(),
                    author: author.to_string(),
                }
            })
            .collect())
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
    /// the two SHAs). Asymmetric: branch first, then target — the merge-tree
    /// result is compared against target's tree.
    pub fn merge_integration_probe_by_sha(
        &self,
        branch_sha: &str,
        target_sha: &str,
    ) -> anyhow::Result<MergeProbeResult> {
        if let Some(cached) = super::sha_cache::merge_add_probe(self, branch_sha, target_sha) {
            return Ok(cached);
        }

        // Orphan branches (no common ancestor) can't be merge-tree simulated
        // (git exits 128 with "refusing to merge unrelated histories") and have
        // no merge-base for patch-id either. Short-circuit: they always have changes.
        if self.merge_base(target_sha, branch_sha)?.is_none() {
            let result = MergeProbeResult {
                would_merge_add: true,
                is_patch_id_match: false,
                is_commits_match: false,
            };
            super::sha_cache::put_merge_add_probe(self, branch_sha, target_sha, result);
            return Ok(result);
        }

        let merge_result = self.would_merge_add_to_target(branch_sha, target_sha)?;
        let result = match merge_result {
            Some(would_add) => MergeProbeResult {
                would_merge_add: would_add,
                is_patch_id_match: false,
                is_commits_match: false,
            },
            None => {
                // merge-tree conflicted — try patch-id fallback.
                // Patch-id errors are non-fatal: if we can't compute patch-ids,
                // conservatively report no match (branch appears not integrated).
                let found = self
                    .patch_id_integration(branch_sha, target_sha)
                    .unwrap_or_default();
                MergeProbeResult {
                    would_merge_add: true,
                    is_patch_id_match: found.squash,
                    is_commits_match: found.commits,
                }
            }
        };
        super::sha_cache::put_merge_add_probe(self, branch_sha, target_sha, result);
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

        let target_sha = snapshot_resolve(self, snapshot, &target).ok()?;

        let (primary, secondary) = match upstream {
            None => (target, None),
            Some(u) => {
                let upstream_sha = snapshot_resolve(self, snapshot, &u).ok()?;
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
        let snapshot = self.inventory_snapshot(None).ok()?;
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
        let sha = snapshot_resolve(self, snapshot, &name).ok()?;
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
    pub(super) fn rev_parse_commit(&self, r: &str) -> anyhow::Result<String> {
        Ok(self
            .run_command(&["rev-parse", "--verify", "--end-of-options", r])?
            .trim()
            .to_string())
    }

    /// Resolve a ref to its commit SHA, skipping git when the input already
    /// looks like a 40-char hex SHA.
    pub(super) fn resolve_to_commit_sha(&self, r: &str) -> anyhow::Result<String> {
        if is_hex_commit_sha(r) {
            return Ok(r.to_string());
        }
        self.rev_parse_commit(r)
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
        let target_sha = self.resolve_to_commit_sha(target_branch)?;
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
        let target_sha = snapshot_resolve(self, snapshot, target)?;

        let (check_local, fallback_upstream) = match upstream {
            None => (true, None),
            Some(u) => {
                let upstream_sha = snapshot_resolve(self, snapshot, &u)?;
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

/// Resolve a ref name through `snapshot`, falling back to an uncached
/// `git rev-parse` for refs the snapshot doesn't carry.
fn snapshot_resolve(
    repo: &Repository,
    snapshot: &RefSnapshot,
    name: &str,
) -> anyhow::Result<String> {
    if let Some(sha) = snapshot.resolve(name) {
        return Ok(sha.to_string());
    }
    Ok(repo
        .run_command(&["rev-parse", "--verify", "--end-of-options", name])?
        .trim()
        .to_string())
}

/// Returns true when `s` is a 40-character hex string — the canonical form
/// of a git commit SHA-1.
fn is_hex_commit_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod snapshot_resolve_tests {
    use super::*;
    use crate::testing::TestRepo;

    #[test]
    fn failed_ancestor_query_is_not_cached_as_false() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        let head = test.git_output(&["rev-parse", "HEAD"]);
        let missing = "1111111111111111111111111111111111111111";
        assert!(super::super::sha_cache::is_ancestor(&repo, missing, &head).is_none());
        assert!(repo.is_ancestor_by_sha(missing, &head).is_err());
        assert!(super::super::sha_cache::is_ancestor(&repo, missing, &head).is_none());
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
        let head_sha_via_fallback = snapshot_resolve(&repo, &snapshot, "HEAD").unwrap();
        let head_sha_direct = repo.run_command(&["rev-parse", "HEAD"]).unwrap();
        assert_eq!(head_sha_via_fallback, head_sha_direct.trim());

        // Bogus ref → error (not a confusing "unknown option" — `--verify`
        // surfaces a clean "Needed a single revision" / "bad revision").
        assert!(snapshot_resolve(&repo, &snapshot, "no-such-ref").is_err());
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
        let feature = rev_parse(&repo, "refs/heads/feature");
        let target = rev_parse(&repo, "refs/heads/target");

        let found = repo.patch_id_integration(&feature, &target).unwrap();
        assert!(
            found.squash,
            "squash commit's patch-id matches feature's; should be detected within the cap"
        );
        assert!(
            found.commits,
            "a one-commit branch's only commit is the squash commit's twin"
        );
    }

    #[test]
    fn bails_when_range_exceeds_cap() {
        let test = TestRepo::new();
        // base..target = 1 (squash) + PATCH_ID_SCAN_MAX_COMMITS pads — one
        // over the cap. The squash is still in the range; we just refuse to
        // diff that far. Asserting `false` while the under-cap case asserts
        // `true` pins the difference to the cap, not the topology. The
        // per-commit check misses too: the squash commit's author time
        // differs from the feature commit's, so it is no candidate.
        build(&test, PATCH_ID_SCAN_MAX_COMMITS);
        let repo = Repository::at(test.root_path()).unwrap();
        let feature = rev_parse(&repo, "refs/heads/feature");
        let target = rev_parse(&repo, "refs/heads/target");

        assert_eq!(
            repo.patch_id_integration(&feature, &target).unwrap(),
            PatchIdIntegration::default(),
            "should bail (no match) when base..target exceeds {PATCH_ID_SCAN_MAX_COMMITS}"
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

    /// Write `content` to `file` and commit it on the current branch.
    fn commit_file(test: &TestRepo, file: &str, content: &str, message: &str) -> String {
        std::fs::write(test.path().join(file), content).unwrap();
        test.run_git(&["add", file]);
        test.run_git(&["commit", "--message", message]);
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

    fn patch_id_integration(test: &TestRepo, branch: &str, target: &str) -> PatchIdIntegration {
        let branch = test.git_output(&["rev-parse", branch]);
        let target = test.git_output(&["rev-parse", target]);
        test.repo.patch_id_integration(&branch, &target).unwrap()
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
        assert_eq!(
            patch_id_integration(&test, "feature", "main"),
            PatchIdIntegration {
                squash: false,
                commits: true
            }
        );
        let snapshot = test.repo.capture_refs().unwrap();
        let signals = compute_integration_lazy(&test.repo, &snapshot, "feature", "main").unwrap();
        assert_eq!(
            check_integration(&signals),
            Some(IntegrationReason::CommitsMatch)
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
        assert!(!patch_id_integration(&test, "feature", "main").commits);
    }

    /// The match is a multiset: each `main` commit vouches for one branch
    /// commit. Branch `+X, -X, +X` against `main` `+X, -X` has one `+X`
    /// without a twin; a second `+X` on `main` supplies it.
    #[test]
    fn twin_counts_as_one_match() {
        let test = rebase_fixture();
        let add = commit_file(&test, "b", "b\nX\n", "add X");
        let remove = commit_file(&test, "b", "b\n", "remove X");
        let add_again = commit_file(&test, "b", "b\nX\n", "add X again");
        rebase_merge_then_reedit(&test, &[&add, &remove]);
        assert!(!patch_id_integration(&test, "feature", "main").commits);

        test.run_git(&["cherry-pick", &add_again]);
        assert!(patch_id_integration(&test, "feature", "main").commits);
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
        assert!(!patch_id_integration(&test, "feature", "main").commits);
    }

    /// An empty commit yields no patch-id, so nothing can vouch for it.
    #[test]
    fn rejects_branch_with_empty_commit() {
        let test = rebase_fixture();
        let first = commit_file(&test, "a", "A1\n", "change a");
        test.run_git(&["commit", "--allow-empty", "--message", "empty"]);
        rebase_merge_then_reedit(&test, &[&first]);
        assert!(!patch_id_integration(&test, "feature", "main").commits);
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
        assert!(patch_id_integration(&test, "feature", "main").commits);

        let snapshot = test.repo.capture_refs().unwrap();
        let signals = compute_integration_lazy(&test.repo, &snapshot, "feature", "main").unwrap();
        assert_eq!(signals.would_merge_add, Some(true));
        assert_eq!(check_integration(&signals), None);
    }

    /// Patch-ids ignore the commit message, so a commit reworded on landing
    /// still has its twin.
    #[test]
    fn detects_reworded_commit() {
        let test = rebase_fixture();
        let first = commit_file(&test, "a", "A1\n", "change a");
        let second = commit_file(&test, "b", "B1\n", "change b");
        rebase_merge_then_reedit(&test, &[&first]);
        test.run_git(&["cherry-pick", "--no-commit", &second]);
        test.run_git(&["commit", "--message", "change b, reworded"]);
        assert!(patch_id_integration(&test, "feature", "main").commits);
    }

    /// The per-commit check is immune to the user's `diff.*` config for the
    /// same reason as the squash check: both sides of each comparison come from
    /// one `diff-tree` pipe (see `detects_squash_merge_under_nondefault_diff_config`).
    #[test]
    fn detects_rebase_merge_under_nondefault_diff_config() {
        let test = TestRepo::new();
        test.run_git(&["config", "diff.context", "25"]);
        test.run_git(&["config", "diff.algorithm", "histogram"]);

        let base: String = (1..=60).map(|i| format!("l{i}\n")).collect();
        commit_file(&test, "file", &base, "base");
        test.run_git(&["switch", "--create", "feature"]);
        let with_first = base.replace("l20\n", "FIRST\n");
        let first = commit_file(&test, "file", &with_first, "first");
        let with_both = with_first.replace("l40\n", "SECOND\n");
        let second = commit_file(&test, "file", &with_both, "second");

        test.run_git(&["switch", "main"]);
        commit_file(&test, "other", "other\n", "unrelated main work");
        test.run_git(&["cherry-pick", &first]);
        test.run_git(&["cherry-pick", &second]);
        commit_file(
            &test,
            "file",
            &with_both.replace("FIRST\n", "PADDED\n"),
            "follow-up on same line",
        );

        let snapshot = test.repo.capture_refs().unwrap();
        let signals = compute_integration_lazy(&test.repo, &snapshot, "feature", "main").unwrap();
        assert_eq!(
            check_integration(&signals),
            Some(IntegrationReason::CommitsMatch),
            "rebase merge must be detected via patch-id regardless of diff.* config"
        );
    }

    /// Append one `git fast-import` commit to `s`.
    fn fast_import_commit(
        s: &mut String,
        mark: usize,
        branch: &str,
        from: Option<usize>,
        (author, committer): (u64, u64),
        changes: &[(&str, usize)],
    ) {
        writeln!(
            s,
            "commit refs/heads/{branch}\nmark :{mark}\nauthor T <t@x> {author} +0000\ncommitter T <t@x> {committer} +0000\ndata 0"
        )
        .unwrap();
        if let Some(from) = from {
            writeln!(s, "from :{from}").unwrap();
        }
        for (path, blob) in changes {
            writeln!(s, "M 100644 :{blob} {path}").unwrap();
        }
        s.push('\n');
    }

    /// Build, via one `git fast-import` stream, a two-commit `feature` and
    /// the `targets` (any of `kept`, `reset`, `amended`), each a rebase merge
    /// of `feature` followed by `n_padding` empty commits:
    ///
    /// ```text
    /// base ─── feature                    (a: A → A1, then b: B → B1)
    ///   ├───── kept ──── pad1 … padN      (both replayed, author identity kept)
    ///   ├───── reset ─── pad1 … padN      (both replayed, author time reset)
    ///   └───── amended ─ pad1 … padN      (identity kept, but b: B → B2)
    /// ```
    ///
    /// Each replayed commit gets a new committer time, so it has a new SHA.
    fn build_rebase_merged(test: &TestRepo, targets: &[&str], n_padding: usize) {
        const T: u64 = 1_700_000_000;
        let mut s = String::new();
        for (mark, data) in [(1, "A"), (2, "B"), (3, "A1"), (4, "B1"), (5, "B2")] {
            writeln!(s, "blob\nmark :{mark}\ndata {}\n{data}", data.len()).unwrap();
        }
        let mut mark = 10;
        fast_import_commit(&mut s, mark, "base", None, (T, T), &[("a", 1), ("b", 2)]);
        let base = mark;
        mark += 1;
        fast_import_commit(
            &mut s,
            mark,
            "feature",
            Some(base),
            (T + 100, T + 100),
            &[("a", 3)],
        );
        mark += 1;
        fast_import_commit(
            &mut s,
            mark,
            "feature",
            Some(mark - 1),
            (T + 101, T + 101),
            &[("b", 4)],
        );
        for &target in targets {
            let (first_author, second_author, second_blob) = match target {
                "kept" => (T + 100, T + 101, 4),
                "reset" => (T + 200, T + 201, 4),
                "amended" => (T + 100, T + 101, 5),
                _ => unreachable!("unknown target {target}"),
            };
            mark += 1;
            fast_import_commit(
                &mut s,
                mark,
                target,
                Some(base),
                (first_author, T + 200),
                &[("a", 3)],
            );
            mark += 1;
            fast_import_commit(
                &mut s,
                mark,
                target,
                Some(mark - 1),
                (second_author, T + 201),
                &[("b", second_blob)],
            );
            for i in 0..n_padding as u64 {
                mark += 1;
                fast_import_commit(
                    &mut s,
                    mark,
                    target,
                    Some(mark - 1),
                    (T + 1000 + i, T + 1000 + i),
                    &[],
                );
            }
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

    /// Past the scan cap, only target commits sharing a branch commit's author
    /// identity are diffed. A forge's rebase merge keeps the identity and is
    /// found; one that reset the author time is missed, the safe direction,
    /// though within the cap the full scan finds it. The identity selects but
    /// never decides: an amended commit keeps it and still has no twin.
    #[test]
    fn past_scan_cap_selects_candidates_by_author_identity() {
        let past = TestRepo::new();
        build_rebase_merged(
            &past,
            &["kept", "reset", "amended"],
            PATCH_ID_SCAN_MAX_COMMITS,
        );
        let found = |target: &str| patch_id_integration(&past, "feature", target);
        assert_eq!(
            found("kept"),
            PatchIdIntegration {
                squash: false,
                commits: true
            }
        );
        assert!(!found("reset").commits);
        assert!(!found("amended").commits);

        let under = TestRepo::new();
        build_rebase_merged(&under, &["reset"], 0);
        assert!(patch_id_integration(&under, "feature", "reset").commits);
    }

    /// The walk cap bounds how far back the per-commit check looks: a rebase
    /// merge [`PATCH_ID_WALK_MAX_COMMITS`] commits back is found, one commit
    /// further back is not.
    #[test]
    fn walk_cap_bounds_the_rebase_merge_check() {
        let test = TestRepo::new();
        build_rebase_merged(&test, &["kept"], PATCH_ID_WALK_MAX_COMMITS - 2);
        assert!(patch_id_integration(&test, "feature", "kept").commits);

        let tree = test.git_output(&["rev-parse", "kept^{tree}"]);
        let over = test.git_output(&["commit-tree", &tree, "-p", "kept", "-m", "pad"]);
        test.run_git(&["update-ref", "refs/heads/over", &over]);
        assert!(!patch_id_integration(&test, "feature", "over").commits);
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

        let err = repo.compute_merge_tree_outcome("HEAD", "HEAD").unwrap_err();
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

        // feature: one commit ahead of main, clean-mergeable, not integrated.
        test.run_git(&["checkout", "-b", "feature"]);
        std::fs::write(test.root_path().join("new.txt"), "content\n").unwrap();
        test.run_git(&["add", "new.txt"]);
        test.run_git(&["commit", "-m", "feature"]);
        test.run_git(&["checkout", "main"]);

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
    fn redirected_object_directory_unregisters_on_drop() {
        let test = TestRepo::with_initial_commit();
        let redirected = test.repo.redirect_objects_for_observation().unwrap();
        let directory = redirected
            .object_store_environment()
            .unwrap()
            .0
            .to_path_buf();
        assert!(
            test.repo
                .cache
                .observation_object_directories
                .contains_key(&directory)
        );

        drop(redirected);

        assert!(
            !test
                .repo
                .cache
                .observation_object_directories
                .contains_key(&directory)
        );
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
