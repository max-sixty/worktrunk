//! Persistent cache for SHA-keyed git command results.
//!
//! Caches the results of expensive git operations keyed on pairs of
//! content-addressed SHAs — diffing commit A against commit B is the same
//! today as last week. One variant (working-tree conflict checks) uses a
//! composite key that includes a tree SHA; see
//! [`Repository::has_merge_conflicts_by_tree_with_base_sha`]. No TTL, no invalidation
//! logic, only a per-kind LRU size bound to prevent unbounded growth.
//!
//! Layout: `.git/wt/cache/{kind}/{key}.json` where `kind` is one of
//! `merge-tree`, `integration-probe`, `branch-patch-id`, `has-added-changes`,
//! `diff-stats`, `ahead-behind`, `merge-base`, or `commit-patch-id`.
//! Symmetric kinds sort the SHA pair so `(A, B)` and `(B, A)` hit the same
//! entry; asymmetric kinds preserve ordering. `commit-patch-id` stores a
//! single bounded map (`entries.json`) of target commit SHA → patch-id so the
//! squash-merge fallback reads all target patch-ids in one I/O. See
//! [`crate::cache`] for read/write/clear mechanics, torn-write semantics, and
//! the user-initiated clear error policy.

use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use super::Repository;
use super::integration::MergeProbeResult;
use crate::cache;
use crate::git::LineDiff;
use crate::git::merge_tree_probe::MergeTreeOutcome;

/// Maximum cached entries per task kind before the LRU sweep removes the
/// oldest entries. Each entry is its own small file, so a full kind occupies
/// 5000 filesystem blocks (~20 MB at 4 KiB) — large enough to cover years of
/// typical use.
const MAX_ENTRIES_PER_KIND: usize = 5000;

const KIND_MERGE_TREE: &str = "merge-tree";
const KIND_INTEGRATION_PROBE: &str = "integration-probe";
const KIND_BRANCH_PATCH_ID: &str = "branch-patch-id";
const KIND_HAS_ADDED_CHANGES: &str = "has-added-changes";
const KIND_DIFF_STATS: &str = "diff-stats";
const KIND_AHEAD_BEHIND: &str = "ahead-behind";
const KIND_MERGE_BASE: &str = "merge-base";
const KIND_COMMIT_PATCH_ID: &str = "commit-patch-id";
const COMMIT_PATCH_IDS_FILE: &str = "entries.json";

/// All cache kind identifiers in use, cleared by [`clear_all`].
const ALL_KINDS: &[&str] = &[
    KIND_MERGE_TREE,
    KIND_INTEGRATION_PROBE,
    KIND_BRANCH_PATCH_ID,
    KIND_HAS_ADDED_CHANGES,
    KIND_DIFF_STATS,
    KIND_AHEAD_BEHIND,
    KIND_MERGE_BASE,
    KIND_COMMIT_PATCH_ID,
];

/// Kinds earlier releases wrote and nothing reads any more. Their entries
/// stay on disk until the user clears state, so [`clear_all`] and
/// [`count_all`] still cover them. `merge-add-probe` trusted merge-driver
/// output when recording a branch as integrated; `is-ancestor` was subsumed
/// by `merge-base` (`merge_base(a, b) == Some(a)`).
const RETIRED_KINDS: &[&str] = &[
    "merge-tree-conflicts",
    "merge-add-stats",
    "merge-add-probe",
    "is-ancestor",
];

/// Build a symmetric filename from a SHA pair (order-independent).
fn symmetric_key(sha1: &str, sha2: &str) -> String {
    if sha1 <= sha2 {
        format!("{sha1}-{sha2}.json")
    } else {
        format!("{sha2}-{sha1}.json")
    }
}

/// Build an asymmetric filename from a SHA pair (order preserved).
fn asymmetric_key(first: &str, second: &str) -> String {
    format!("{first}-{second}.json")
}

// merge-tree (asymmetric)

/// Look up the outcome a [`crate::git::merge_tree_probe::probe`] recorded for
/// `git merge-tree --write-tree <a> <b>`, `b` being its cache key.
///
/// Asymmetric: the outcome's line counts measure the merged tree against `a`.
pub(super) fn merge_tree(repo: &Repository, a: &str, b: &str) -> Option<MergeTreeOutcome> {
    cache::read(repo, KIND_MERGE_TREE, &asymmetric_key(a, b))
}

/// Directory holding the recorded merge-tree outcomes.
pub(crate) fn merge_tree_dir(repo: &Repository) -> PathBuf {
    cache::cache_dir(repo, KIND_MERGE_TREE)
}

/// Record a merge-tree outcome in a directory from [`merge_tree_dir`],
/// triggering an LRU sweep if the per-kind entry bound is exceeded. Takes
/// the directory so the merge-tree supervisor needn't discover the
/// repository (see [`crate::git::merge_tree_probe`]).
pub(crate) fn put_merge_tree_in(dir: &Path, a: &str, b: &str, outcome: &MergeTreeOutcome) {
    cache::write_json(&dir.join(asymmetric_key(a, b)), outcome);
    cache::sweep_lru(dir, MAX_ENTRIES_PER_KIND);
}

// integration probe (asymmetric)

/// Look up a cached `merge_integration_probe_by_sha(branch, target)` result.
///
/// The key is order-dependent: the merge result is compared against
/// `target`'s tree, so swapping arguments changes the semantics.
pub(super) fn integration_probe(
    repo: &Repository,
    branch_sha: &str,
    target_sha: &str,
) -> Option<MergeProbeResult> {
    cache::read(
        repo,
        KIND_INTEGRATION_PROBE,
        &asymmetric_key(branch_sha, target_sha),
    )
}

/// Store a `merge_integration_probe_by_sha(branch, target)` result, triggering
/// an LRU sweep if the per-kind entry bound is exceeded.
pub(super) fn put_integration_probe(
    repo: &Repository,
    branch_sha: &str,
    target_sha: &str,
    value: MergeProbeResult,
) {
    cache::write_with_lru(
        repo,
        KIND_INTEGRATION_PROBE,
        &asymmetric_key(branch_sha, target_sha),
        &value,
        MAX_ENTRIES_PER_KIND,
    );
}

// commit-patch-id (single-file map keyed by target commit SHA)

/// Load the cached `commit_sha -> Option<patch_id>` map.
///
/// Each entry is a single commit's `git diff-tree --ignore-submodules=none
/// --stdin --patch --full-index | git patch-id --verbatim` hash (`None` for
/// merge, root, or empty commits that emit no diff). Keeping target commits in
/// one file avoids hundreds of per-commit file reads when checking target
/// history across conflicting branches.
pub(super) fn commit_patch_ids(repo: &Repository) -> IndexMap<String, Option<String>> {
    cache::read(repo, KIND_COMMIT_PATCH_ID, COMMIT_PATCH_IDS_FILE).unwrap_or_default()
}

/// Persist the `commit_sha -> Option<patch_id>` map atomically, trimming the
/// oldest entries when the map exceeds [`MAX_ENTRIES_PER_KIND`].
///
/// Uses atomic replacement so concurrent readers never observe a half-written
/// snapshot of the multi-entry file; write failures degrade silently.
pub(super) fn put_commit_patch_ids(
    repo: &Repository,
    entries: &mut IndexMap<String, Option<String>>,
) {
    if entries.len() > MAX_ENTRIES_PER_KIND {
        let excess = entries.len() - MAX_ENTRIES_PER_KIND;
        entries.drain(..excess);
    }
    let dir = cache::cache_dir(repo, KIND_COMMIT_PATCH_ID);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::debug!(path = %dir.display(), error = %e, "cache: failed to create dir");
        return;
    }
    let Ok(json) = serde_json::to_string(entries) else {
        return;
    };
    let path = dir.join(COMMIT_PATCH_IDS_FILE);
    if let Err(e) = crate::utils::write_atomically(&path, &json) {
        tracing::debug!(path = %path.display(), error = %e, "cache: failed to write {}", path.display());
    }
}

// branch-patch-id (asymmetric: merge-base -> branch tip)

/// Look up a cached combined branch patch-id for `(merge_base, branch_sha)`.
///
/// Stored per key rather than inside `commit-patch-id/entries.json` so
/// parallel conflicting branches write independently in O(1) without rewriting
/// the shared target-commit map.
pub(super) fn branch_patch_id(
    repo: &Repository,
    merge_base: &str,
    branch_sha: &str,
) -> Option<String> {
    cache::read(
        repo,
        KIND_BRANCH_PATCH_ID,
        &asymmetric_key(merge_base, branch_sha),
    )
}

/// Store a combined branch patch-id for `(merge_base, branch_sha)`.
pub(super) fn put_branch_patch_id(
    repo: &Repository,
    merge_base: &str,
    branch_sha: &str,
    patch_id: &str,
) {
    cache::write_with_lru(
        repo,
        KIND_BRANCH_PATCH_ID,
        &asymmetric_key(merge_base, branch_sha),
        &patch_id,
        MAX_ENTRIES_PER_KIND,
    );
}

// has-added-changes (asymmetric)

/// Look up a cached `has_added_changes_by_sha(branch_sha, target_sha)` result.
///
/// Asymmetric: diff from merge-base to branch is directional.
pub(super) fn has_added_changes(
    repo: &Repository,
    branch_sha: &str,
    target_sha: &str,
) -> Option<bool> {
    cache::read(
        repo,
        KIND_HAS_ADDED_CHANGES,
        &asymmetric_key(branch_sha, target_sha),
    )
}

/// Store a `has_added_changes_by_sha(branch_sha, target_sha)` result.
pub(super) fn put_has_added_changes(
    repo: &Repository,
    branch_sha: &str,
    target_sha: &str,
    value: bool,
) {
    cache::write_with_lru(
        repo,
        KIND_HAS_ADDED_CHANGES,
        &asymmetric_key(branch_sha, target_sha),
        &value,
        MAX_ENTRIES_PER_KIND,
    );
}

// diff-stats (asymmetric)

/// Look up cached `branch_diff_stats(base_sha, head_sha)` result.
///
/// Asymmetric: diff from merge-base(base,head)..head is directional.
pub(super) fn diff_stats(repo: &Repository, base_sha: &str, head_sha: &str) -> Option<LineDiff> {
    cache::read(repo, KIND_DIFF_STATS, &asymmetric_key(base_sha, head_sha))
}

/// Store a `branch_diff_stats(base_sha, head_sha)` result.
pub(super) fn put_diff_stats(repo: &Repository, base_sha: &str, head_sha: &str, value: LineDiff) {
    cache::write_with_lru(
        repo,
        KIND_DIFF_STATS,
        &asymmetric_key(base_sha, head_sha),
        &value,
        MAX_ENTRIES_PER_KIND,
    );
}

// ahead-behind (asymmetric)

/// Look up a cached `ahead_behind(base_sha, head_sha)` result `(ahead, behind)`.
///
/// Asymmetric: the counts are relative to `base_sha`, so swapping the
/// arguments swaps `ahead` and `behind` — a different question, a
/// different entry. Content-addressed and never stale: the two commit
/// SHAs fix the merge-base and both rev-list counts.
pub(super) fn ahead_behind(
    repo: &Repository,
    base_sha: &str,
    head_sha: &str,
) -> Option<(usize, usize)> {
    cache::read(repo, KIND_AHEAD_BEHIND, &asymmetric_key(base_sha, head_sha))
}

/// Store an `ahead_behind(base_sha, head_sha)` result.
pub(super) fn put_ahead_behind(
    repo: &Repository,
    base_sha: &str,
    head_sha: &str,
    value: (usize, usize),
) {
    cache::write_with_lru(
        repo,
        KIND_AHEAD_BEHIND,
        &asymmetric_key(base_sha, head_sha),
        &value,
        MAX_ENTRIES_PER_KIND,
    );
}

// merge-base (symmetric)

/// Look up a cached `merge_base_by_sha(sha1, sha2)` result.
///
/// The value is `Option<String>`: `Some(sha)` is the common ancestor,
/// `None` is an orphan pair (no common ancestor). So the return type is
/// `Option<Option<String>>`: the outer `None` is a cache miss, the inner
/// `None` is a cached orphan. Symmetric — `(A, B)` and `(B, A)` hit the
/// same entry, matching `merge-base(A, B) == merge-base(B, A)`.
pub(super) fn merge_base(repo: &Repository, sha1: &str, sha2: &str) -> Option<Option<String>> {
    cache::read(repo, KIND_MERGE_BASE, &symmetric_key(sha1, sha2))
}

/// Store a `merge_base_by_sha(sha1, sha2)` result.
pub(super) fn put_merge_base(repo: &Repository, sha1: &str, sha2: &str, value: &Option<String>) {
    cache::write_with_lru(
        repo,
        KIND_MERGE_BASE,
        &symmetric_key(sha1, sha2),
        value,
        MAX_ENTRIES_PER_KIND,
    );
}

// Maintenance

/// Clear all cached SHA-keyed entries, returning the count removed. Called
/// by `wt config state clear`; see [`cache::clear_json_files`] for the
/// missing-dir / concurrent-removal / error-propagation semantics.
pub fn clear_all(repo: &Repository) -> anyhow::Result<usize> {
    let mut cleared = 0;
    for kind in ALL_KINDS.iter().chain(RETIRED_KINDS) {
        cleared += cache::clear_json_files(&cache::cache_dir(repo, kind))?;
    }
    Ok(cleared)
}

/// Count all cached SHA-keyed entries across every kind.
///
/// Called by `wt config state get` to surface the same state that
/// `clear_all` would sweep, preserving get ↔ clear parity.
pub fn count_all(repo: &Repository) -> usize {
    ALL_KINDS
        .iter()
        .chain(RETIRED_KINDS)
        .map(|kind| cache::count_json_files(&cache::cache_dir(repo, kind)))
        .sum()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::testing::TestRepo;

    // Key formatting

    #[test]
    fn test_symmetric_key_sorts_pair() {
        assert_eq!(symmetric_key("aaaa", "bbbb"), "aaaa-bbbb.json");
        assert_eq!(symmetric_key("bbbb", "aaaa"), "aaaa-bbbb.json");
        assert_eq!(
            symmetric_key("deadbeef", "deadbeef"),
            "deadbeef-deadbeef.json"
        );
    }

    #[test]
    fn test_asymmetric_key_preserves_order() {
        assert_eq!(asymmetric_key("aaaa", "bbbb"), "aaaa-bbbb.json");
        assert_eq!(asymmetric_key("bbbb", "aaaa"), "bbbb-aaaa.json");
    }

    // Round-trip file I/O

    fn clean() -> MergeTreeOutcome {
        MergeTreeOutcome::Clean {
            tree: "tttt".to_string(),
            diff: Some(LineDiff {
                added: 1,
                deleted: 0,
            }),
        }
    }

    #[test]
    fn test_merge_tree_roundtrip() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        let dir = merge_tree_dir(&repo);

        assert_eq!(merge_tree(&repo, "aaaa", "bbbb"), None);

        put_merge_tree_in(&dir, "aaaa", "bbbb", &clean());
        assert_eq!(merge_tree(&repo, "aaaa", "bbbb"), Some(clean()));

        // Asymmetric: the line counts are measured against the first commit
        assert_eq!(merge_tree(&repo, "bbbb", "aaaa"), None);

        // Overwrite with a new value
        put_merge_tree_in(&dir, "aaaa", "bbbb", &MergeTreeOutcome::Conflict);
        assert_eq!(
            merge_tree(&repo, "aaaa", "bbbb"),
            Some(MergeTreeOutcome::Conflict)
        );
    }

    #[test]
    fn test_integration_probe_roundtrip() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        assert_eq!(integration_probe(&repo, "aaaa", "bbbb"), None);

        let value = MergeProbeResult {
            would_merge_add: true,
            is_patch_id_match: false,
        };
        put_integration_probe(&repo, "aaaa", "bbbb", value);
        assert_eq!(integration_probe(&repo, "aaaa", "bbbb"), Some(value));

        // Asymmetric: swapped args miss
        assert_eq!(integration_probe(&repo, "bbbb", "aaaa"), None);
    }

    #[test]
    fn test_kinds_are_isolated() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        put_merge_tree_in(&merge_tree_dir(&repo), "aaaa", "bbbb", &clean());
        // Same SHA pair in a different kind is a separate entry
        assert_eq!(integration_probe(&repo, "aaaa", "bbbb"), None);
    }

    #[test]
    fn test_corrupt_entry_returns_none() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        let dir = merge_tree_dir(&repo);
        put_merge_tree_in(&dir, "aaaa", "bbbb", &clean());

        fs::write(
            dir.join(asymmetric_key("aaaa", "bbbb")),
            "not valid json {{{",
        )
        .unwrap();

        assert_eq!(merge_tree(&repo, "aaaa", "bbbb"), None);
    }

    // Cache consultation by has_merge_conflicts

    #[test]
    fn test_has_merge_conflicts_reads_cache() {
        let test = TestRepo::with_initial_commit();

        // Create a diverged feature branch with a clean merge (non-fast-forward,
        // so merge-tree actually runs instead of short-circuiting).
        test.run_git(&["checkout", "-b", "feature"]);
        fs::write(test.root_path().join("new.txt"), "content\n").unwrap();
        test.run_git(&["add", "new.txt"]);
        test.run_git(&["commit", "-m", "Add file"]);
        test.run_git(&["checkout", "main"]);
        fs::write(test.root_path().join("main-only.txt"), "main\n").unwrap();
        test.run_git(&["add", "main-only.txt"]);
        test.run_git(&["commit", "-m", "Main commit"]);

        let main_sha = test.git_output(&["rev-parse", "main"]);
        let feature_sha = test.git_output(&["rev-parse", "feature"]);

        let repo = Repository::at(test.root_path()).unwrap();

        // First call: real computation — clean merge → false
        assert!(
            !repo
                .has_merge_conflicts_by_sha(&main_sha, &feature_sha)
                .unwrap()
        );

        // Tamper with the cache file to return the wrong answer
        let dir = merge_tree_dir(&repo);
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_str().is_some_and(|s| s.ends_with(".json")))
            .collect();
        assert_eq!(entries.len(), 1, "exactly one cache entry expected");
        put_merge_tree_in(&dir, &main_sha, &feature_sha, &MergeTreeOutcome::Conflict);

        // Second call on a fresh Repository reads the tampered value from the
        // persistent cache.
        let repo2 = Repository::at(test.root_path()).unwrap();
        assert!(
            repo2
                .has_merge_conflicts_by_sha(&main_sha, &feature_sha)
                .unwrap()
        );
    }

    #[test]
    fn test_ancestor_and_fast_forward_skip_merge_tree_probe() {
        let test = TestRepo::with_initial_commit();

        // feature is strictly ahead of main (fast-forward); merged is an ancestor of main.
        test.run_git(&["checkout", "-b", "merged"]);
        test.run_git(&["checkout", "main"]);
        fs::write(test.root_path().join("main.txt"), "m\n").unwrap();
        test.run_git(&["add", "main.txt"]);
        test.run_git(&["commit", "-m", "Main"]);
        test.run_git(&["checkout", "-b", "feature"]);
        fs::write(test.root_path().join("feat.txt"), "f\n").unwrap();
        test.run_git(&["add", "feat.txt"]);
        test.run_git(&["commit", "-m", "Feature"]);
        test.run_git(&["checkout", "main"]);

        let main_sha = test.git_output(&["rev-parse", "main"]);
        let merged_sha = test.git_output(&["rev-parse", "merged"]);
        let feature_sha = test.git_output(&["rev-parse", "feature"]);

        let repo = Repository::at(test.root_path()).unwrap();
        assert!(
            !repo
                .has_merge_conflicts_by_sha(&main_sha, &merged_sha)
                .unwrap()
        );
        assert!(
            !repo
                .has_merge_conflicts_by_sha(&main_sha, &feature_sha)
                .unwrap()
        );
        assert!(
            repo.merge_add_diff_stats_by_sha(&main_sha, &merged_sha)
                .unwrap()
                .is_empty()
        );
        let ff_diff = repo
            .merge_add_diff_stats_by_sha(&main_sha, &feature_sha)
            .unwrap();
        assert_eq!((ff_diff.added, ff_diff.deleted), (1, 0));

        // Neither ancestor nor fast-forward wrote a merge-tree cache entry.
        assert_eq!(cache::count_json_files(&merge_tree_dir(&repo)), 0);
    }

    #[test]
    fn test_has_merge_conflicts_by_tree_uses_composite_cache_key() {
        let test = TestRepo::with_initial_commit();

        // Create a feature branch with a staged change
        test.run_git(&["checkout", "-b", "feature"]);
        fs::write(test.root_path().join("dirty.txt"), "uncommitted\n").unwrap();
        test.run_git(&["add", "dirty.txt"]);

        let branch_head = test.git_output(&["rev-parse", "HEAD"]);
        let tree_sha = test.git_output(&["write-tree"]);
        let main_sha = test.git_output(&["rev-parse", "main"]);

        let repo = Repository::at(test.root_path()).unwrap();

        // Call with composite keying — computes and caches
        let result = repo
            .has_merge_conflicts_by_tree_with_base_sha(&main_sha, &branch_head, &tree_sha)
            .unwrap();
        assert!(!result, "a staged new file merges cleanly");

        // Verify the cache entry uses the composite key
        let dir = merge_tree_dir(&repo);
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_str().is_some_and(|s| s.ends_with(".json")))
            .collect();
        assert_eq!(entries.len(), 1, "exactly one cache entry expected");

        let filename = entries[0].file_name().to_string_lossy().into_owned();
        assert!(
            filename.contains(&tree_sha),
            "cache filename should contain tree SHA ({tree_sha}), got: {filename}"
        );

        // Tamper with the cache and verify a fresh repo reads the tampered value
        let tampered = MergeTreeOutcome::Conflict;
        fs::write(entries[0].path(), serde_json::to_string(&tampered).unwrap()).unwrap();

        let repo2 = Repository::at(test.root_path()).unwrap();
        let cached = repo2
            .has_merge_conflicts_by_tree_with_base_sha(&main_sha, &branch_head, &tree_sha)
            .unwrap();
        assert!(cached, "should read the tampered conflict from the cache");
    }

    #[test]
    fn test_has_merge_conflicts_by_tree_invalidates_on_branch_head_change() {
        let test = TestRepo::with_initial_commit();

        // Set up a common ancestor with shared.txt
        fs::write(test.root_path().join("shared.txt"), "initial\n").unwrap();
        test.run_git(&["add", "shared.txt"]);
        test.run_git(&["commit", "-m", "base: add shared.txt"]);

        // Create feature branch from this point, then diverge both branches
        test.run_git(&["checkout", "-b", "feature"]);
        fs::write(test.root_path().join("shared.txt"), "feature content\n").unwrap();
        test.run_git(&["add", "shared.txt"]);
        test.run_git(&["commit", "-m", "feature: modify shared.txt"]);

        test.run_git(&["checkout", "main"]);
        fs::write(test.root_path().join("shared.txt"), "main content\n").unwrap();
        test.run_git(&["add", "shared.txt"]);
        test.run_git(&["commit", "-m", "main: modify shared.txt"]);

        // Back to feature, stage an extra file
        test.run_git(&["checkout", "feature"]);
        fs::write(test.root_path().join("extra.txt"), "extra\n").unwrap();
        test.run_git(&["add", "extra.txt"]);

        let head_before = test.git_output(&["rev-parse", "HEAD"]);
        let tree1 = test.git_output(&["write-tree"]);
        let main_sha = test.git_output(&["rev-parse", "main"]);

        let repo = Repository::at(test.root_path()).unwrap();

        // Before rebase: feature conflicts with main (both modified shared.txt)
        let result_before = repo
            .has_merge_conflicts_by_tree_with_base_sha(&main_sha, &head_before, &tree1)
            .unwrap();
        assert!(result_before, "should conflict before rebase");

        // Unstage, rebase, then re-stage (rebase requires a clean index)
        test.run_git(&["reset", "HEAD", "extra.txt"]);
        fs::remove_file(test.root_path().join("extra.txt")).unwrap();
        test.run_git(&["rebase", "main", "--strategy-option=theirs"]);

        // Re-stage the same extra file
        fs::write(test.root_path().join("extra.txt"), "extra\n").unwrap();
        test.run_git(&["add", "extra.txt"]);

        let head_after = test.git_output(&["rev-parse", "HEAD"]);
        let tree2 = test.git_output(&["write-tree"]);

        assert_ne!(
            head_before, head_after,
            "branch HEAD should change after rebase"
        );

        let repo2 = Repository::at(test.root_path()).unwrap();
        let result_after = repo2
            .has_merge_conflicts_by_tree_with_base_sha(&main_sha, &head_after, &tree2)
            .unwrap();

        // After rebase onto main, feature is based on main — no conflicts
        assert!(
            !result_after,
            "should not conflict after rebase (different branch HEAD = different cache key)"
        );
    }

    #[test]
    fn test_merge_integration_probe_reads_cache() {
        let test = TestRepo::with_initial_commit();
        // Use a diverged squash-merged branch so merge-tree actually runs and
        // persists to `integration-probe` (trivial ancestors/fast-forwards
        // short-circuit without writing to disk).
        let (main_sha, feature_sha) = squash_merged_fixture(&test);

        let repo = Repository::at(test.root_path()).unwrap();

        // First call: feature is squash-integrated → would_merge_add=false
        let real = repo
            .merge_integration_probe_by_sha(&feature_sha, &main_sha)
            .unwrap();
        assert!(!real.would_merge_add);

        // Tamper with the cache to flip the answer
        let dir = cache::cache_dir(&repo, KIND_INTEGRATION_PROBE);
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_str().is_some_and(|s| s.ends_with(".json")))
            .collect();
        assert_eq!(entries.len(), 1, "exactly one cache entry expected");
        let tampered = MergeProbeResult {
            would_merge_add: true,
            is_patch_id_match: true,
        };
        fs::write(entries[0].path(), serde_json::to_string(&tampered).unwrap()).unwrap();

        // Fresh repo reads the tampered cache
        let repo2 = Repository::at(test.root_path()).unwrap();
        let cached = repo2
            .merge_integration_probe_by_sha(&feature_sha, &main_sha)
            .unwrap();
        assert!(cached.would_merge_add);
        assert!(cached.is_patch_id_match);
    }

    // Round-trip: commit-patch-id, has-added-changes, diff-stats

    #[test]
    fn test_commit_patch_ids_roundtrip_and_bound() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        assert!(commit_patch_ids(&repo).is_empty());

        let mut map = IndexMap::new();
        map.insert("aaaa".to_string(), Some("1111".to_string()));
        map.insert("bbbb".to_string(), None);
        put_commit_patch_ids(&repo, &mut map);

        let loaded = commit_patch_ids(&repo);
        assert_eq!(loaded.get("aaaa"), Some(&Some("1111".to_string())));
        assert_eq!(loaded.get("bbbb"), Some(&None));

        // Exceeding MAX_ENTRIES_PER_KIND trims the oldest entries to MAX_ENTRIES_PER_KIND.
        let mut big = IndexMap::with_capacity(MAX_ENTRIES_PER_KIND + 5);
        for i in 0..(MAX_ENTRIES_PER_KIND + 5) {
            big.insert(format!("{i:040x}"), Some(format!("{i:040x}")));
        }
        put_commit_patch_ids(&repo, &mut big);
        assert_eq!(big.len(), MAX_ENTRIES_PER_KIND);
        assert!(!big.contains_key(&format!("{:040x}", 0)));
        assert!(big.contains_key(&format!("{:040x}", MAX_ENTRIES_PER_KIND + 4)));
    }

    #[test]
    fn test_has_added_changes_roundtrip() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        assert_eq!(has_added_changes(&repo, "aaaa", "bbbb"), None);

        put_has_added_changes(&repo, "aaaa", "bbbb", false);
        assert_eq!(has_added_changes(&repo, "aaaa", "bbbb"), Some(false));

        // Asymmetric: swapped args miss
        assert_eq!(has_added_changes(&repo, "bbbb", "aaaa"), None);
    }

    #[test]
    fn test_diff_stats_roundtrip() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        assert_eq!(diff_stats(&repo, "aaaa", "bbbb"), None);

        let value = LineDiff {
            added: 42,
            deleted: 7,
        };
        put_diff_stats(&repo, "aaaa", "bbbb", value);
        assert_eq!(diff_stats(&repo, "aaaa", "bbbb"), Some(value));

        // Asymmetric: swapped args miss
        assert_eq!(diff_stats(&repo, "bbbb", "aaaa"), None);
    }

    #[test]
    fn test_ahead_behind_roundtrip() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        assert_eq!(ahead_behind(&repo, "aaaa", "bbbb"), None);

        put_ahead_behind(&repo, "aaaa", "bbbb", (3, 5));
        assert_eq!(ahead_behind(&repo, "aaaa", "bbbb"), Some((3, 5)));

        // Asymmetric: swapped args miss (the question "ahead/behind relative
        // to bbbb" is distinct from "relative to aaaa")
        assert_eq!(ahead_behind(&repo, "bbbb", "aaaa"), None);

        // Overwrite with a new value
        put_ahead_behind(&repo, "aaaa", "bbbb", (0, 0));
        assert_eq!(ahead_behind(&repo, "aaaa", "bbbb"), Some((0, 0)));
    }

    // Cache consultation: is_ancestor (via merge-base), has_added_changes, branch_diff_stats

    #[test]
    fn test_is_ancestor_reads_merge_base_cache() {
        let test = TestRepo::with_initial_commit();

        test.run_git(&["checkout", "-b", "feature"]);
        fs::write(test.root_path().join("new.txt"), "content\n").unwrap();
        test.run_git(&["add", "new.txt"]);
        test.run_git(&["commit", "-m", "Feature"]);
        test.run_git(&["checkout", "main"]);

        let feature_sha = test.git_output(&["rev-parse", "feature"]);
        let main_sha = test.git_output(&["rev-parse", "main"]);

        let repo = Repository::at(test.root_path()).unwrap();

        // feature is NOT an ancestor of main (main didn't merge feature)
        assert!(!repo.is_ancestor_by_sha(&feature_sha, &main_sha).unwrap());

        // Tamper with merge-base cache to report feature_sha as the merge base
        let dir = cache::cache_dir(&repo, KIND_MERGE_BASE);
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_str().is_some_and(|s| s.ends_with(".json")))
            .collect();
        assert_eq!(entries.len(), 1);
        fs::write(entries[0].path(), format!("\"{feature_sha}\"")).unwrap();

        let repo2 = Repository::at(test.root_path()).unwrap();
        assert!(repo2.is_ancestor_by_sha(&feature_sha, &main_sha).unwrap());
    }

    #[test]
    fn test_has_added_changes_reads_cache() {
        let test = TestRepo::with_initial_commit();

        test.run_git(&["checkout", "-b", "feature"]);
        fs::write(test.root_path().join("new.txt"), "content\n").unwrap();
        test.run_git(&["add", "new.txt"]);
        test.run_git(&["commit", "-m", "Feature"]);
        test.run_git(&["checkout", "main"]);

        let feature_sha = test.git_output(&["rev-parse", "feature"]);
        let main_sha = test.git_output(&["rev-parse", "main"]);

        let repo = Repository::at(test.root_path()).unwrap();

        // feature has added changes compared to main
        assert!(
            repo.has_added_changes_by_sha(&feature_sha, &main_sha)
                .unwrap()
        );

        // Tamper with cache to flip the answer
        let dir = cache::cache_dir(&repo, KIND_HAS_ADDED_CHANGES);
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_str().is_some_and(|s| s.ends_with(".json")))
            .collect();
        assert_eq!(entries.len(), 1);
        fs::write(entries[0].path(), "false").unwrap();

        let repo2 = Repository::at(test.root_path()).unwrap();
        assert!(
            !repo2
                .has_added_changes_by_sha(&feature_sha, &main_sha)
                .unwrap()
        );

        // Advancing main leaves merge_base(main, feature) unchanged, so the
        // cached (feature, merge_base) entry still hits without re-diffing.
        fs::write(test.root_path().join("other.txt"), "main moved\n").unwrap();
        test.run_git(&["add", "other.txt"]);
        test.run_git(&["commit", "-m", "Advance main"]);
        let main2_sha = test.git_output(&["rev-parse", "main"]);
        let repo3 = Repository::at(test.root_path()).unwrap();
        assert!(
            !repo3
                .has_added_changes_by_sha(&feature_sha, &main2_sha)
                .unwrap()
        );
    }

    #[test]
    fn test_ahead_behind_reads_cache() {
        let test = TestRepo::with_initial_commit();

        test.run_git(&["checkout", "-b", "feature"]);
        fs::write(test.root_path().join("new.txt"), "content\n").unwrap();
        test.run_git(&["add", "new.txt"]);
        test.run_git(&["commit", "-m", "Feature"]);

        let main_sha = test.git_output(&["rev-parse", "main"]);
        let feature_sha = test.git_output(&["rev-parse", "feature"]);

        let repo = Repository::at(test.root_path()).unwrap();

        // Real computation: feature is 1 ahead, 0 behind main
        assert_eq!(
            repo.ahead_behind_by_sha(&main_sha, &feature_sha).unwrap(),
            (1, 0)
        );

        // Tamper with cache to return different counts
        let dir = cache::cache_dir(&repo, KIND_AHEAD_BEHIND);
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_str().is_some_and(|s| s.ends_with(".json")))
            .collect();
        assert_eq!(entries.len(), 1);
        fs::write(entries[0].path(), "[9,8]").unwrap();

        let repo2 = Repository::at(test.root_path()).unwrap();
        assert_eq!(
            repo2.ahead_behind_by_sha(&main_sha, &feature_sha).unwrap(),
            (9, 8)
        );
    }

    #[test]
    fn test_branch_diff_stats_reads_cache() {
        let test = TestRepo::with_initial_commit();

        test.run_git(&["checkout", "-b", "feature"]);
        fs::write(test.root_path().join("new.txt"), "content\n").unwrap();
        test.run_git(&["add", "new.txt"]);
        test.run_git(&["commit", "-m", "Feature"]);
        test.run_git(&["checkout", "main"]);

        let repo = Repository::at(test.root_path()).unwrap();

        // Real computation
        let real = repo.branch_diff_stats("main", "feature").unwrap();
        assert_eq!(real.added, 1);
        assert_eq!(real.deleted, 0);

        // Tamper with cache to return different stats
        let dir = cache::cache_dir(&repo, KIND_DIFF_STATS);
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_str().is_some_and(|s| s.ends_with(".json")))
            .collect();
        assert_eq!(entries.len(), 1);
        let tampered = LineDiff {
            added: 999,
            deleted: 888,
        };
        fs::write(entries[0].path(), serde_json::to_string(&tampered).unwrap()).unwrap();

        let repo2 = Repository::at(test.root_path()).unwrap();
        let cached = repo2.branch_diff_stats("main", "feature").unwrap();
        assert_eq!(cached.added, 999);
        assert_eq!(cached.deleted, 888);

        // Advancing main leaves merge_base(main, feature) unchanged, so the
        // cached (merge_base, feature) entry still hits without re-diffing.
        fs::write(test.root_path().join("other.txt"), "main moved\n").unwrap();
        test.run_git(&["add", "other.txt"]);
        test.run_git(&["commit", "-m", "Advance main"]);
        let repo3 = Repository::at(test.root_path()).unwrap();
        let cached_after_advance = repo3.branch_diff_stats("main", "feature").unwrap();
        assert_eq!(cached_after_advance.added, 999);
        assert_eq!(cached_after_advance.deleted, 888);
    }

    /// Squash-merge `feature` into `main`, then land unrelated work on `main`.
    /// Returns `(main_sha, feature_sha)`.
    fn squash_merged_fixture(test: &TestRepo) -> (String, String) {
        fs::write(test.root_path().join("f.txt"), "a\n").unwrap();
        test.run_git(&["add", "f.txt"]);
        test.run_git(&["commit", "-m", "Base"]);
        test.run_git(&["checkout", "-b", "feature"]);
        fs::write(test.root_path().join("f.txt"), "a\nb\nc\n").unwrap();
        test.run_git(&["commit", "-am", "Feature"]);
        test.run_git(&["checkout", "main"]);
        test.run_git(&["merge", "--squash", "feature"]);
        test.run_git(&["commit", "-m", "Squash feature"]);
        fs::write(test.root_path().join("other.txt"), "x\n").unwrap();
        test.run_git(&["add", "other.txt"]);
        test.run_git(&["commit", "-m", "Unrelated"]);
        (
            test.git_output(&["rev-parse", "main"]),
            test.git_output(&["rev-parse", "feature"]),
        )
    }

    #[test]
    fn test_merge_add_diff_stats_measures_merged_tree_and_records_it() {
        let test = TestRepo::with_initial_commit();
        let (main_sha, feature_sha) = squash_merged_fixture(&test);

        let repo = Repository::at(test.root_path()).unwrap();
        // The three-dot diff still reports the squashed branch's own lines.
        let three_dot = repo
            .branch_diff_stats_by_sha(&main_sha, &feature_sha)
            .unwrap();
        assert_eq!((three_dot.added, three_dot.deleted), (2, 0));
        // Merging it would add nothing.
        let merge_add = repo
            .merge_add_diff_stats_by_sha(&main_sha, &feature_sha)
            .unwrap();
        assert!(merge_add.is_empty(), "{merge_add:?}");
        assert_eq!(
            merge_tree(&repo, &main_sha, &feature_sha),
            Some(MergeTreeOutcome::Clean {
                tree: test.git_output(&["rev-parse", "main^{tree}"]),
                diff: Some(merge_add),
            })
        );
    }

    #[test]
    fn test_merge_add_diff_stats_falls_back_to_three_dot_on_conflict() {
        let test = TestRepo::with_initial_commit();
        fs::write(test.root_path().join("f.txt"), "a\n").unwrap();
        test.run_git(&["add", "f.txt"]);
        test.run_git(&["commit", "-m", "Base"]);
        test.run_git(&["checkout", "-b", "feature"]);
        fs::write(test.root_path().join("f.txt"), "feature\nb\n").unwrap();
        test.run_git(&["commit", "-am", "Feature"]);
        test.run_git(&["checkout", "main"]);
        fs::write(test.root_path().join("f.txt"), "main\n").unwrap();
        test.run_git(&["commit", "-am", "Main"]);
        let main_sha = test.git_output(&["rev-parse", "main"]);
        let feature_sha = test.git_output(&["rev-parse", "feature"]);

        let repo = Repository::at(test.root_path()).unwrap();
        let stats = repo
            .merge_add_diff_stats_by_sha(&main_sha, &feature_sha)
            .unwrap();
        assert_eq!(
            stats,
            repo.branch_diff_stats_by_sha(&main_sha, &feature_sha)
                .unwrap()
        );
        assert_eq!((stats.added, stats.deleted), (2, 1));
    }

    #[test]
    fn test_merge_add_diff_stats_orphan_is_empty() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&["checkout", "--orphan", "orphan"]);
        fs::write(test.root_path().join("orphan.txt"), "o\n").unwrap();
        test.run_git(&["add", "orphan.txt"]);
        test.run_git(&["commit", "-m", "Orphan"]);
        let main_sha = test.git_output(&["rev-parse", "main"]);
        let orphan_sha = test.git_output(&["rev-parse", "orphan"]);

        let repo = Repository::at(test.root_path()).unwrap();
        assert!(
            repo.merge_add_diff_stats_by_sha(&main_sha, &orphan_sha)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_merge_add_diff_stats_sparse_checkout_filters_and_skips_cache() {
        let test = TestRepo::with_initial_commit();
        fs::create_dir_all(test.root_path().join("visible")).unwrap();
        fs::create_dir_all(test.root_path().join("hidden")).unwrap();
        fs::write(test.root_path().join("visible/v.txt"), "v\n").unwrap();
        fs::write(test.root_path().join("hidden/h.txt"), "h\n").unwrap();
        test.run_git(&["add", "."]);
        test.run_git(&["commit", "-m", "Base"]);
        test.run_git(&["checkout", "-b", "feature"]);
        fs::write(test.root_path().join("visible/v.txt"), "v\nv2\n").unwrap();
        fs::write(test.root_path().join("hidden/h.txt"), "h\nh2\nh3\n").unwrap();
        test.run_git(&["commit", "-am", "Feature"]);
        test.run_git(&["checkout", "main"]);
        let main_sha = test.git_output(&["rev-parse", "main"]);
        let feature_sha = test.git_output(&["rev-parse", "feature"]);
        test.run_git(&["sparse-checkout", "init", "--cone"]);
        test.run_git(&["sparse-checkout", "set", "visible"]);

        let repo = Repository::at(test.root_path()).unwrap();
        let stats = repo
            .merge_add_diff_stats_by_sha(&main_sha, &feature_sha)
            .unwrap();
        assert_eq!((stats.added, stats.deleted), (1, 0), "only visible/ counts");

        // The recorded outcome counts every path, so a later run measures again.
        let repo2 = Repository::at(test.root_path()).unwrap();
        assert_eq!(
            repo2
                .merge_add_diff_stats_by_sha(&main_sha, &feature_sha)
                .unwrap(),
            stats
        );
    }

    #[test]
    fn test_clear_all_covers_all_kinds() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        // Populate one entry in each kind
        put_merge_tree_in(&merge_tree_dir(&repo), "a", "b", &clean());
        put_integration_probe(
            &repo,
            "a",
            "b",
            MergeProbeResult {
                would_merge_add: true,
                is_patch_id_match: false,
            },
        );
        put_branch_patch_id(&repo, "a", "b", "deadbeef");
        let mut patch_ids = IndexMap::new();
        patch_ids.insert("a".to_string(), Some("1".to_string()));
        put_commit_patch_ids(&repo, &mut patch_ids);
        put_has_added_changes(&repo, "a", "b", true);
        put_diff_stats(
            &repo,
            "a",
            "b",
            LineDiff {
                added: 1,
                deleted: 0,
            },
        );
        put_ahead_behind(&repo, "a", "b", (1, 0));
        put_merge_base(&repo, "a", "b", &Some("c".to_string()));

        let cleared = clear_all(&repo).unwrap();
        assert_eq!(cleared, 8, "should clear one entry per kind");

        // All kinds should be empty
        assert_eq!(merge_tree(&repo, "a", "b"), None);
        assert_eq!(integration_probe(&repo, "a", "b"), None);
        assert_eq!(branch_patch_id(&repo, "a", "b"), None);
        assert!(commit_patch_ids(&repo).is_empty());
        assert_eq!(has_added_changes(&repo, "a", "b"), None);
        assert_eq!(diff_stats(&repo, "a", "b"), None);
        assert_eq!(ahead_behind(&repo, "a", "b"), None);
        assert_eq!(merge_base(&repo, "a", "b"), None);
    }

    #[test]
    fn test_clear_all_covers_retired_kinds() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        // Entries an earlier release left under kinds nothing writes any more.
        for kind in RETIRED_KINDS {
            cache::write_json(&cache::cache_dir(&repo, kind).join("a-b.json"), &true);
        }
        assert_eq!(count_all(&repo), RETIRED_KINDS.len());

        assert_eq!(clear_all(&repo).unwrap(), RETIRED_KINDS.len());
        assert_eq!(count_all(&repo), 0);
    }

    #[test]
    fn test_retired_merge_add_probe_entry_is_ignored_and_cleared() {
        let test = TestRepo::with_initial_commit();

        test.run_git(&["checkout", "-b", "feature"]);
        fs::write(test.root_path().join("new.txt"), "content\n").unwrap();
        test.run_git(&["add", "new.txt"]);
        test.run_git(&["commit", "-m", "Feature"]);
        test.run_git(&["checkout", "main"]);
        // Diverge main so the probe runs `merge-tree` and persists to
        // `integration-probe` instead of short-circuiting as a fast-forward.
        fs::write(test.root_path().join("other.txt"), "main\n").unwrap();
        test.run_git(&["add", "other.txt"]);
        test.run_git(&["commit", "-m", "Main"]);

        let feature_sha = test.git_output(&["rev-parse", "feature"]);
        let main_sha = test.git_output(&["rev-parse", "main"]);

        let repo = Repository::at(test.root_path()).unwrap();
        let retired_entry = cache::cache_dir(&repo, "merge-add-probe")
            .join(asymmetric_key(&feature_sha, &main_sha));
        cache::write_json(
            &retired_entry,
            &MergeProbeResult {
                would_merge_add: false,
                is_patch_id_match: false,
            },
        );

        let probe = repo
            .merge_integration_probe_by_sha(&feature_sha, &main_sha)
            .unwrap();
        assert!(
            probe.would_merge_add,
            "retired merge-add-probe entry must be ignored"
        );
        assert_eq!(
            integration_probe(&repo, &feature_sha, &main_sha),
            Some(probe)
        );
        assert!(retired_entry.exists());

        clear_all(&repo).unwrap();
        assert!(!retired_entry.exists());
        assert_eq!(count_all(&repo), 0);
    }

    #[test]
    fn test_merge_base_roundtrip() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        assert_eq!(merge_base(&repo, "aaaa", "bbbb"), None);

        // A common ancestor: outer Some, inner Some(sha).
        put_merge_base(&repo, "aaaa", "bbbb", &Some("cccc".to_string()));
        assert_eq!(
            merge_base(&repo, "aaaa", "bbbb"),
            Some(Some("cccc".to_string()))
        );
        // Symmetric: swapped args hit the same entry.
        assert_eq!(
            merge_base(&repo, "bbbb", "aaaa"),
            Some(Some("cccc".to_string()))
        );

        // An orphan pair: outer Some (cached), inner None (no ancestor).
        put_merge_base(&repo, "dddd", "eeee", &None);
        assert_eq!(merge_base(&repo, "dddd", "eeee"), Some(None));
    }

    #[test]
    fn test_merge_base_reads_cache() {
        let test = TestRepo::with_initial_commit();

        test.run_git(&["checkout", "-b", "feature"]);
        fs::write(test.root_path().join("new.txt"), "content\n").unwrap();
        test.run_git(&["add", "new.txt"]);
        test.run_git(&["commit", "-m", "Feature"]);

        let main_sha = test.git_output(&["rev-parse", "main"]);
        let feature_sha = test.git_output(&["rev-parse", "feature"]);

        let repo = Repository::at(test.root_path()).unwrap();

        // Real computation: feature descends from main, so the merge base is main.
        assert_eq!(
            repo.merge_base_by_sha(&main_sha, &feature_sha).unwrap(),
            Some(main_sha.clone())
        );

        // Tamper with the persisted entry; a fresh repo (cold in-memory front)
        // reads the disk back.
        let dir = cache::cache_dir(&repo, KIND_MERGE_BASE);
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_str().is_some_and(|s| s.ends_with(".json")))
            .collect();
        assert_eq!(entries.len(), 1);
        fs::write(entries[0].path(), "\"deadbeef\"").unwrap();

        let repo2 = Repository::at(test.root_path()).unwrap();
        assert_eq!(
            repo2.merge_base_by_sha(&main_sha, &feature_sha).unwrap(),
            Some("deadbeef".to_string())
        );
    }
}
