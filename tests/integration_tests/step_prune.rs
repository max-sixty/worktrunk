//! Integration tests for `wt step prune`

use crate::common::{
    BareRepoTest, TEST_EPOCH, TestRepo, make_snapshot_cmd, repo, repo_with_remote,
    setup_temp_snapshot_settings,
};
use ansi_str::AnsiStr;
use insta::assert_snapshot;
use insta_cmd::assert_cmd_snapshot;
use rstest::rstest;

/// No merged worktrees — nothing to prune
#[rstest]
fn test_prune_no_merged(mut repo: TestRepo) {
    repo.commit("initial");

    // Create a worktree with a unique commit (not merged into main)
    repo.add_worktree_with_commit("feature", "f.txt", "content", "feature commit");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--dry-run", "--min-age=0s"],
        None
    ));
}

/// A merged worktree holding another checkout stays and says why, in the
/// preview and the removal alike, while a plain merged worktree still goes.
#[rstest]
fn test_prune_skips_worktree_containing_worktree(mut repo: TestRepo) {
    std::fs::write(repo.root_path().join(".gitignore"), ".worktrees/\n").unwrap();
    repo.commit("Ignore nested worktrees");
    let parent = repo.add_worktree("parent");
    let nested = repo.add_worktree_at_path("child", &parent.join(".worktrees/child"));
    let work = nested.join("uncommitted.txt");
    std::fs::write(&work, "only copy").unwrap();
    let plain = repo.add_worktree("plain");

    assert_cmd_snapshot!(
        "prune_skips_worktree_containing_worktree_dry_run",
        make_snapshot_cmd(&repo, "step", &["prune", "--dry-run", "--min-age=0s"], None)
    );
    let mut cmd = make_snapshot_cmd(&repo, "step", &["prune", "--yes", "--min-age=0s"], None);
    cmd.env("RAYON_NUM_THREADS", "1"); // deterministic output order
    assert_cmd_snapshot!(cmd);
    assert_eq!(std::fs::read_to_string(&work).unwrap(), "only copy");
    assert!(parent.join(".git").exists());
    assert!(!plain.exists());
}

/// A full disk doesn't keep prune from finding a merged worktree: removing it
/// is how to free some space. The repository has no diverged branch, whose
/// check would need to write objects.
#[cfg(unix)]
#[rstest]
#[case::preview(&["--dry-run"])]
#[case::remove(&[])]
fn test_prune_on_full_disk(#[case] args: &[&str]) {
    use crate::common::{full_disk_wt_command, make_index_stale};

    let mut repo = TestRepo::with_initial_commit();
    let merged = repo.add_worktree("merged");
    make_index_stale(&merged.join("file.txt"));

    let output = full_disk_wt_command(&repo)
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .args(args)
        .output()
        .unwrap();

    let text = [output.stdout, output.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    assert!(output.status.success(), "{text}");
    assert!(!text.contains("No merged worktrees"), "{text}");
    assert_eq!(merged.exists(), !args.is_empty(), "{text}");
}

/// Prune dry-run shows merged worktrees.
///
/// Two worktrees exercise the "N worktrees" plural path in the dry-run hint.
#[rstest]
fn test_prune_dry_run(mut repo: TestRepo) {
    repo.commit("initial");

    // Create worktrees at same commit as main (look merged)
    repo.add_worktree("merged-a");
    repo.add_worktree("merged-b");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--dry-run", "--min-age=0s"],
        None
    ));

    // Verify worktrees still exist (dry run)
    let parent = repo.root_path().parent().unwrap();
    assert!(
        parent.join("repo.merged-a").exists(),
        "Dry run should not remove worktrees"
    );
    assert!(
        parent.join("repo.merged-b").exists(),
        "Dry run should not remove worktrees"
    );
}

/// Prune actually removes merged worktrees
#[rstest]
fn test_prune_removes_merged(mut repo: TestRepo) {
    repo.commit("initial");

    // Create a worktree at same commit as main (integrated)
    repo.add_worktree("merged-branch");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--yes", "--min-age=0s"],
        None
    ));

    // Verify worktree was removed (non-current removal — no placeholder created)
    let worktree_path = repo
        .root_path()
        .parent()
        .unwrap()
        .join("repo.merged-branch");
    assert!(!worktree_path.exists(), "Worktree should be fully removed");
}

/// Prune skips worktrees with unique commits (not merged)
#[rstest]
fn test_prune_skips_unmerged(mut repo: TestRepo) {
    repo.commit("initial");

    // One merged worktree
    repo.add_worktree("merged-one");

    // One unmerged worktree (has a unique commit)
    repo.add_worktree_with_commit("unmerged", "u.txt", "content", "unmerged commit");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--yes", "--min-age=0s"],
        None
    ));

    // Merged worktree removed (non-current — no placeholder)
    let merged_path = repo.root_path().parent().unwrap().join("repo.merged-one");
    assert!(
        !merged_path.exists(),
        "Merged worktree should be fully removed"
    );

    // Unmerged worktree still exists
    let unmerged_path = repo.root_path().parent().unwrap().join("repo.unmerged");
    assert!(unmerged_path.exists(), "Unmerged worktree should remain");
}

/// Min-age guard: worktrees younger than threshold are skipped.
///
/// With test epoch (Jan 2025) and real file creation (the current time),
/// epoch_now() returns a time before the file was created, so age is 0 — always
/// younger than any positive threshold. This verifies the guard works.
#[rstest]
fn test_prune_min_age_skips_young(mut repo: TestRepo) {
    repo.commit("initial");

    // Create a worktree at same commit as main (would be pruned without age guard)
    repo.add_worktree("young-branch");

    // Default min-age (1d) — worktree appears "young" due to test epoch
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--dry-run"],
        None
    ));

    // Verify worktree still exists
    let worktree_path = repo.root_path().parent().unwrap().join("repo.young-branch");
    assert!(worktree_path.exists(), "Young worktree should be skipped");
}

/// Prune multiple merged worktrees at once
#[rstest]
fn test_prune_multiple(mut repo: TestRepo) {
    repo.commit("initial");

    repo.add_worktree("merged-a");
    repo.add_worktree("merged-b");
    repo.add_worktree("merged-c");

    let mut cmd = make_snapshot_cmd(&repo, "step", &["prune", "--yes", "--min-age=0s"], None);
    cmd.env("RAYON_NUM_THREADS", "1"); // deterministic output order
    assert_cmd_snapshot!(cmd);

    // All merged worktrees removed (non-current — no placeholders)
    let parent = repo.root_path().parent().unwrap();
    assert!(
        !parent.join("repo.merged-a").exists(),
        "merged-a should be fully removed"
    );
    assert!(
        !parent.join("repo.merged-b").exists(),
        "merged-b should be fully removed"
    );
    assert!(
        !parent.join("repo.merged-c").exists(),
        "merged-c should be fully removed"
    );
}

/// Prune skips unmerged detached HEAD worktrees
#[rstest]
fn test_prune_skips_unmerged_detached(mut repo: TestRepo) {
    repo.commit("initial");

    // Merged worktree — should be pruned
    repo.add_worktree("merged-branch");

    // Unmerged worktree with detached HEAD — should be skipped (not integrated)
    repo.add_worktree_with_commit("detached-branch", "d.txt", "data", "detached commit");
    repo.detach_head_in_worktree("detached-branch");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--dry-run", "--min-age=0s"],
        None
    ));

    // Both worktrees still exist (dry run)
    let parent = repo.root_path().parent().unwrap();
    assert!(parent.join("repo.merged-branch").exists());
    assert!(parent.join("repo.detached-branch").exists());
}

/// Prune removes integrated detached HEAD worktrees
#[rstest]
fn test_prune_removes_integrated_detached(mut repo: TestRepo) {
    repo.commit("initial");

    // Worktree at same commit as main, then detach — integrated and detached
    repo.add_worktree("detached-integrated");
    repo.detach_head_in_worktree("detached-integrated");

    let mut cmd = make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--yes", "--min-age=0s", "--foreground"],
        None,
    );
    cmd.env("RAYON_NUM_THREADS", "1"); // deterministic output order
    assert_cmd_snapshot!(cmd);

    // Worktree was removed (non-current — no placeholder)
    let parent = repo.root_path().parent().unwrap();
    assert!(
        !parent.join("repo.detached-integrated").exists(),
        "Worktree should be fully removed"
    );
}

/// Prune removes multiple integrated detached HEAD worktrees (exercises plural "worktrees")
#[rstest]
fn test_prune_removes_multiple_detached(mut repo: TestRepo) {
    repo.commit("initial");

    // Two worktrees at same commit as main, then detach both
    repo.add_worktree("detached-a");
    repo.detach_head_in_worktree("detached-a");
    repo.add_worktree("detached-b");
    repo.detach_head_in_worktree("detached-b");

    let mut cmd = make_snapshot_cmd(&repo, "step", &["prune", "--yes", "--min-age=0s"], None);
    cmd.env("RAYON_NUM_THREADS", "1"); // deterministic output order
    assert_cmd_snapshot!(cmd);

    let parent = repo.root_path().parent().unwrap();
    assert!(
        !parent.join("repo.detached-a").exists(),
        "detached-a should be fully removed"
    );
    assert!(
        !parent.join("repo.detached-b").exists(),
        "detached-b should be fully removed"
    );
}

/// Prune removes an integrated detached-HEAD worktree through the synchronous
/// fallback when the rename-into-trash fast path is blocked.
///
/// A detached worktree has no branch, so the fallback's branch deletion is a
/// no-op — this covers that arm of `delete_removed_worktree_branch`.
#[rstest]
fn test_prune_detached_worktree_rename_fallback(mut repo: TestRepo) {
    repo.commit("initial");
    let wt_path = repo.add_worktree("detached-fallback");
    repo.detach_head_in_worktree("detached-fallback");

    // Pre-create a file at the computed staged path so `std::fs::rename`
    // fails and prune takes the synchronous non-current fallback.
    let trash_dir = crate::common::resolve_git_common_dir(repo.root_path()).join("wt/trash");
    std::fs::create_dir_all(&trash_dir).unwrap();
    let staged_path = trash_dir.join(format!(
        "{}-{}",
        wt_path.file_name().unwrap().to_string_lossy(),
        crate::common::TEST_EPOCH
    ));
    std::fs::write(&staged_path, "blocking file to force fallback").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "prune should remove a detached worktree via the fallback; stderr:\n{stderr}"
    );
    assert!(
        !wt_path.exists(),
        "the detached worktree should be removed before prune exits"
    );

    let _ = std::fs::remove_file(&staged_path);
}

/// Prune skips locked worktrees
#[rstest]
fn test_prune_skips_locked(mut repo: TestRepo) {
    repo.commit("initial");

    // Merged worktree — should be pruned
    repo.add_worktree("merged-branch");

    // Locked worktree at same commit — should be skipped
    repo.add_worktree("locked-branch");
    repo.lock_worktree("locked-branch", Some("in use"));

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--yes", "--min-age=0s"],
        None
    ));

    // Merged removed (non-current — no placeholder), locked remains
    let parent = repo.root_path().parent().unwrap();
    assert!(
        !parent.join("repo.merged-branch").exists(),
        "Merged worktree should be fully removed"
    );
    assert!(
        parent.join("repo.locked-branch").exists(),
        "Locked worktree should be skipped"
    );
}

/// Regression for #2936: an unborn worktree (`git worktree add --orphan`) has
/// HEAD = `0000…`, so its branch name doesn't resolve via `git rev-parse`.
/// Prune used to abort with `fatal: Needed a single revision` while checking
/// branch integration. The conservative fix is to skip such worktrees from
/// the prune candidate set — they have no commits to integrate.
#[rstest]
fn test_prune_skips_unborn_worktree(mut repo: TestRepo) {
    repo.commit("initial");

    // Merged worktree — should still be pruned alongside the unborn one.
    repo.add_worktree("merged-branch");

    let orphan_path = repo.root_path().parent().unwrap().join("repo.orphan");
    let out = repo
        .git_command()
        .args([
            "worktree",
            "add",
            "--orphan",
            "-b",
            "orphan",
            orphan_path.to_str().unwrap(),
        ])
        .run()
        .unwrap();
    assert!(
        out.status.success(),
        "git worktree add --orphan failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let output = repo
        .wt_command()
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("Needed a single revision"),
        "wt step prune should not bail on unborn worktrees, got stderr:\n{stderr}"
    );
    assert!(
        output.status.success(),
        "wt step prune should succeed; stderr:\n{stderr}"
    );

    let parent = repo.root_path().parent().unwrap();
    assert!(
        !parent.join("repo.merged-branch").exists(),
        "merged worktree should still be pruned"
    );
    assert!(
        orphan_path.exists(),
        "unborn worktree is skipped (not a prune candidate), so it should remain"
    );
}

/// The unborn-worktree skip above, in a SHA-256 repository. Git reports an
/// unborn HEAD there as 64 zeros, not 40, so a skip keyed on the SHA-1 null
/// OID let the worktree through to `git rev-parse` and aborted the prune.
#[test]
fn test_prune_skips_unborn_worktree_in_sha256_repo() {
    let repo = TestRepo::init_repo(&[
        "init",
        "--quiet",
        "--initial-branch=main",
        "--object-format=sha256",
    ]);
    repo.commit("initial");

    let orphan_path = repo.root_path().parent().unwrap().join("repo.orphan");
    repo.run_git(&[
        "worktree",
        "add",
        "--orphan",
        "-b",
        "orphan",
        orphan_path.to_str().unwrap(),
    ]);

    let output = repo
        .wt_command()
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "wt step prune should skip the unborn worktree; stderr:\n{stderr}"
    );
    assert!(orphan_path.exists(), "unborn worktree should remain");
}

/// Prune deletes orphan branches (integrated branches without worktrees).
///
/// Two orphan branches exercise the "N branches" plural path in the summary.
/// Uses a far-future epoch so branches pass the reflog age guard through the
/// normal age-check path (rather than bypassing with --min-age=0s).
#[rstest]
fn test_prune_orphan_branches(mut repo: TestRepo) {
    repo.commit("initial");

    // Create two branches at HEAD (integrated) without worktrees
    repo.create_branch("orphan-a");
    repo.create_branch("orphan-b");

    // Create an unmerged branch (has a unique commit via worktree, then remove worktree)
    let unmerged_path =
        repo.add_worktree_with_commit("unmerged-orphan", "u.txt", "data", "unique commit");
    repo.run_git(&["worktree", "remove", unmerged_path.to_str().unwrap()]);

    // Far-future epoch: branches appear ~5 years old, passing the default 1d guard
    let mut cmd = make_snapshot_cmd(&repo, "step", &["prune", "--yes"], None);
    cmd.env("WORKTRUNK_TEST_EPOCH", "1893456000"); // 2030-01-01
    cmd.env("RAYON_NUM_THREADS", "1"); // deterministic output order

    assert_cmd_snapshot!(cmd);

    // The unmerged orphan has a unique commit, so prune keeps it
    repo.run_git(&["rev-parse", "--verify", "refs/heads/unmerged-orphan"]);
}

/// Orphan branches (no worktree) respect the min-age guard via reflog timestamps.
///
/// The branch is created at GIT_COMMITTER_DATE=2025-01-01T00:00:00Z, so its
/// reflog entry is epoch 1735689600, and a test epoch 30 minutes later
/// (1735691400) makes it 30 minutes old, younger than the default 1d. The
/// commit it points at is a month older: the guard ages the branch, not the
/// commit, so `git branch <name> main` on a days-old tip still counts as new.
#[rstest]
fn test_prune_orphan_branch_min_age(repo: TestRepo) {
    repo.git_command()
        .env("GIT_AUTHOR_DATE", "2024-12-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2024-12-01T00:00:00Z")
        .args(["commit", "--allow-empty", "-m", "initial"])
        .run()
        .unwrap();

    // Create a branch at HEAD (integrated) without a worktree
    repo.create_branch("orphan-integrated");

    // Epoch 30 minutes after GIT_COMMITTER_DATE → branch appears 30min old, < 1d
    let mut cmd = make_snapshot_cmd(&repo, "step", &["prune", "--yes"], None);
    cmd.env("WORKTRUNK_TEST_EPOCH", "1735691400"); // 2025-01-01T00:30:00Z

    assert_cmd_snapshot!(cmd);
}

/// Bare-clone `repo` into `clone.git` beside it. Like any `git clone --bare`,
/// the clone stores its branches in `packed-refs` and writes them no reflogs.
fn bare_clone(repo: &TestRepo) -> std::path::PathBuf {
    let clone = repo.home_path().join("clone.git");
    repo.run_git(&["clone", "--bare", ".", clone.to_str().unwrap()]);
    clone
}

/// Set a file's mtime to `age_secs` before `TEST_EPOCH`.
fn set_age(path: &std::path::Path, age_secs: u64) {
    let written = std::time::UNIX_EPOCH + std::time::Duration::from_secs(TEST_EPOCH - age_secs);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(written)
        .unwrap();
}

/// Orphan branches without a reflog are aged by when their ref was last written.
///
/// `git clone --bare` writes no reflogs and stores the branches it brings down
/// in `packed-refs`; a later fetch into `refs/heads/*` writes a new branch as a
/// loose ref, also without a reflog. The two files are dated a month and an
/// hour before TEST_EPOCH, so each branch's age shows which file it was read
/// from: `cloned` is a candidate, and `fetched` is skipped as younger than 1d.
#[rstest]
fn test_prune_orphan_branch_min_age_without_reflog(repo: TestRepo) {
    repo.create_branch("cloned");
    let clone = bare_clone(&repo);
    repo.run_git_in(
        &clone,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/heads/*",
        ],
    );
    repo.create_branch("fetched");
    repo.run_git_in(&clone, &["fetch", "origin"]);

    for branch in ["cloned", "fetched"] {
        let ref_name = format!("refs/heads/{branch}");
        let output = repo
            .git_command()
            .args(["reflog", "exists", &ref_name])
            .current_dir(&clone)
            .run()
            .unwrap();
        assert!(!output.status.success(), "{branch} should have no reflog");
    }

    set_age(&clone.join("packed-refs"), 30 * 24 * 60 * 60);
    set_age(&clone.join("refs/heads/fetched"), 60 * 60);

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--dry-run"],
        Some(&clone)
    ));
}

/// Prune's own removals don't re-date the branches it has yet to check.
///
/// Deleting a packed branch rewrites `packed-refs`, which dates every branch
/// without a reflog, and removals run while the scan is still checking later
/// candidates. Two month-old packed branches in a bare clone go through a
/// `git` shim that holds `packed-b`'s reflog read until `packed-a`'s deletion
/// has finished, so `packed-b` is aged after that rewrite; both must still be
/// removed. If that later read fails, JSON must retain the earlier removal.
/// Unix-only for the same `CreateProcess` shim reason as the canary below.
#[cfg(unix)]
#[rstest]
#[case::success(false)]
#[case::scan_failure(true)]
fn test_prune_removals_keep_packed_branch_ages(repo: TestRepo, #[case] scan_failure: bool) {
    repo.create_branch("packed-a");
    repo.create_branch("packed-b");
    let clone = bare_clone(&repo);
    set_age(&clone.join("packed-refs"), 30 * 24 * 60 * 60);

    let mut cmd = repo.wt_command();
    // Two scan threads, so `packed-a`'s check can finish while `packed-b`'s
    // waits in the shim whichever order the scan takes them in.
    cmd.current_dir(&clone).env("RAYON_NUM_THREADS", "2");
    let git_wrapper_dir = repo.home_path().join("git-wrapper");
    std::fs::create_dir_all(&git_wrapper_dir).unwrap();
    write_deletion_ordering_git_wrapper(&git_wrapper_dir, &which::which("git").unwrap());
    crate::common::prepend_path(&mut cmd, &git_wrapper_dir);
    let barrier_dir = repo.home_path().join("barrier");
    std::fs::create_dir_all(&barrier_dir).unwrap();
    cmd.env("WT_TEST_BARRIER_DIR", &barrier_dir);
    if scan_failure {
        cmd.env("WORKTRUNK_TEST_FAIL_REFLOG_READ", "1");
    }

    let output = cmd
        .args(["step", "prune", "--yes", "--format=json"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.success(), !scan_failure, "{stderr}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let removed = result.as_array().unwrap();
    assert_eq!(removed.len(), if scan_failure { 1 } else { 2 }, "{result}");
    assert_eq!(removed[0]["branch"], "packed-a");
    assert_eq!(removed[0]["branch_outcome"], "deleted");
    if scan_failure {
        assert!(stderr.contains("checking branch integration"), "{stderr}");
        assert!(stderr.contains("reflog read failed"), "{stderr}");
    }
    assert!(
        barrier_dir.join("deleted-packed-a").exists(),
        "the shim never saw packed-a deleted:\n{stderr}"
    );
    assert!(
        !barrier_dir.join("timeout").exists(),
        "packed-b's reflog read waited out the shim, so it was aged before packed-a's deletion:\n{stderr}"
    );
    let output = repo
        .git_command()
        .args(["branch", "--format=%(refname:short)"])
        .current_dir(&clone)
        .run()
        .unwrap();
    let branches = String::from_utf8_lossy(&output.stdout);
    for name in ["packed-a", "packed-b"] {
        assert_eq!(
            branches.lines().any(|branch| branch == name),
            scan_failure && name == "packed-b",
            "unexpected retention of {name}:\n{stderr}"
        );
    }
}

/// Prune can remove a mix of branch-only and worktree candidates in one run.
#[rstest]
fn test_prune_mixed_worktree_and_orphan_branch(mut repo: TestRepo) {
    repo.commit("initial");

    // Branch-only candidate: integrated orphan branch without a worktree.
    repo.create_branch("orphan-mixed");

    // Worktree candidate: integrated worktree at the same commit as main.
    repo.add_worktree("merged-mixed");

    let mut cmd = make_snapshot_cmd(&repo, "step", &["prune", "--yes", "--min-age=0s"], None);
    cmd.env("RAYON_NUM_THREADS", "1"); // deterministic output order
    assert_cmd_snapshot!(cmd);

    let parent = repo.root_path().parent().unwrap();
    assert!(
        !parent.join("repo.merged-mixed").exists(),
        "Worktree should be fully removed"
    );
}

/// Prune from a merged worktree removes it last (CandidateKind::Current).
///
/// Skipped on Windows: Windows locks the current working directory, preventing
/// `git worktree remove` from deleting it.
#[rstest]
#[cfg(not(target_os = "windows"))]
fn test_prune_current_worktree(mut repo: TestRepo) {
    repo.commit("initial");

    // Create a worktree at same commit as main
    let wt_path = repo.add_worktree("current-merged");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--yes", "--min-age=0s"],
        Some(&wt_path)
    ));

    // Current worktree was removed
    crate::common::assert_worktree_removed(&wt_path);
}

/// Checking whether a branch under `merge=union` landed runs a merge driver, and
/// git writes the driver's input files where it runs. In the current worktree,
/// the check for uncommitted changes beside it took them for untracked files.
#[rstest]
fn test_prune_merge_driver_leaves_current_worktree_clean(mut repo: TestRepo) {
    let logs: Vec<_> = (0..6).map(|i| format!("CHANGELOG-{i}")).collect();
    let write = |dir: &std::path::Path, name: &str, content: &str| {
        std::fs::write(dir.join(name), content).unwrap();
    };
    let root = repo.root_path().to_path_buf();
    write(&root, ".gitattributes", "CHANGELOG-* merge=union\n");
    for log in &logs {
        write(&root, log, "- old\n");
    }
    repo.commit("base");
    let mut paths = Vec::new();
    for log in &logs {
        let path = repo.add_worktree(&log.to_lowercase());
        write(&path, log, "- mine\n- old\n");
        repo.run_git_in(&path, &["commit", "-am", "Entry"]);
        paths.push(path);
    }
    for log in &logs {
        write(&root, log, "- theirs\n- mine\n- old\n");
    }
    repo.commit("Every entry, squashed, beside another");

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--dry-run",
            "--min-age=0s",
            "--format=json",
        ])
        .current_dir(&paths[0])
        .output()
        .unwrap();
    let pruned: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(pruned.as_array().unwrap().len(), 6, "{output:?}");
}

/// Prune handles stale/prunable worktrees (directory deleted but git metadata remains)
#[rstest]
fn test_prune_stale_worktree(mut repo: TestRepo) {
    repo.commit("initial");

    // Create a worktree at same commit (integrated), then delete its directory
    let wt_path = repo.add_worktree("stale-branch");
    std::fs::remove_dir_all(&wt_path).unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--yes", "--min-age=0s"],
        None
    ));
}

/// Extract the `worktree <path>` line for the entry whose path ends with
/// `dir_name` from `git worktree list --porcelain` output.
///
/// Returns git's own path string verbatim — the exact form `wt` emits in its
/// JSON `path` field, since `WorktreeInfo::path` is `PathBuf::from(this)`.
/// Deriving the expected value this way avoids the Windows mismatch where
/// `std::fs::canonicalize` yields a `\\?\` verbatim, backslash-separated path
/// while git reports a forward-slash one.
fn porcelain_worktree_path<'a>(porcelain: &'a str, dir_name: &str) -> &'a str {
    porcelain
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .find(|path| {
            std::path::Path::new(path)
                .file_name()
                .is_some_and(|name| name == dir_name)
        })
        .unwrap_or_else(|| panic!("no worktree ending in {dir_name} in:\n{porcelain}"))
}

/// Prune handles stale detached metadata without deleting any branch.
#[rstest]
fn test_prune_stale_detached_worktree(repo: TestRepo) {
    repo.commit("initial");

    let wt_path = repo
        .root_path()
        .parent()
        .unwrap()
        .join("repo.stale-detached");
    repo.run_git(&[
        "worktree",
        "add",
        "--detach",
        wt_path.to_str().unwrap(),
        "HEAD",
    ]);
    let branches_before = repo.git_output(&["branch", "--format=%(refname:short)"]);

    std::fs::remove_dir_all(&wt_path).unwrap();
    let list_before = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(
        list_before.contains("prunable"),
        "Git should report stale detached worktree metadata before prune"
    );
    // Use git's own path string for the expectation — `wt`'s JSON `path` is
    // `PathBuf::from` of exactly this, with no re-canonicalization.
    let wt_path_str = porcelain_worktree_path(&list_before, "repo.stale-detached");

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--yes",
            "--min-age=0s",
            "--format=json",
            "--foreground",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "prune failed\nstderr:\n{stderr}");

    let items: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        items.len(),
        1,
        "expected one pruned item\nstderr:\n{stderr}"
    );
    assert!(items[0]["branch"].is_null());
    assert_eq!(items[0]["kind"].as_str(), Some("stale_worktree"));
    assert_eq!(items[0]["path"].as_str(), Some(wt_path_str));

    let list_after = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(
        !list_after.contains(wt_path_str),
        "Stale detached worktree metadata should be pruned"
    );
    let branches_after = repo.git_output(&["branch", "--format=%(refname:short)"]);
    assert_eq!(
        branches_after, branches_before,
        "Pruning stale detached metadata should not delete branches"
    );
}

/// Prune unregisters a stale entry whose directory remains, as `git worktree
/// prune` does, and leaves the directory and its files in place. Git calls an
/// entry prunable once the `.git` file inside it goes, which a temp-dir sweep
/// that deletes idle files and keeps directories does. `git worktree remove`
/// refuses such an entry, so handing it to git would fail the whole prune with
/// git's `validation failed` error.
#[rstest]
fn test_prune_unregisters_stale_entries_whose_directory_remains(mut repo: TestRepo) {
    repo.commit("initial");
    let branch_path = repo.add_worktree("dotgit-gone");
    let detached_path = repo
        .root_path()
        .parent()
        .unwrap()
        .join("repo.detached-dotgit-gone");
    repo.run_git(&[
        "worktree",
        "add",
        "--detach",
        detached_path.to_str().unwrap(),
        "HEAD",
    ]);
    for path in [&branch_path, &detached_path] {
        std::fs::remove_file(path.join(".git")).unwrap();
        std::fs::write(path.join("leftover.txt"), "kept").unwrap();
    }
    let list_before = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert_eq!(
        list_before.matches("prunable").count(),
        2,
        "git should report both entries prunable; worktrees:\n{list_before}"
    );

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--yes",
            "--min-age=0s",
            "--format=json",
            "--foreground",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "prune failed\nstderr:\n{stderr}");

    let items: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let mut pruned: Vec<_> = items
        .iter()
        .map(|item| (item["kind"].as_str(), item["branch"].as_str()))
        .collect();
    pruned.sort();
    assert_eq!(
        pruned,
        [
            (Some("branch_only"), Some("dotgit-gone")),
            (Some("stale_worktree"), None)
        ],
        "stderr:\n{stderr}"
    );

    let list_after = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(
        !list_after.contains("prunable"),
        "both entries should be unregistered; worktrees:\n{list_after}"
    );
    for path in [&branch_path, &detached_path] {
        assert!(
            path.join("leftover.txt").is_file(),
            "{} should keep its files",
            path.display()
        );
    }
}

/// Prune keeps a stale entry whose registration holds what unregistering it
/// would destroy — staged changes, or a git operation partway through — and
/// removes a clean one beside them. `git worktree repair` can bring either
/// back only while the registration survives.
#[rstest]
fn test_prune_keeps_stale_entries_holding_work(mut repo: TestRepo) {
    repo.commit("initial");
    repo.add_worktree("merged");
    std::fs::remove_dir_all(repo.worktree_path("merged")).unwrap();

    // Staged work, and only the `.git` file gone: the shape repair restores.
    let staged = repo.add_worktree("staged");
    std::fs::write(staged.join("new.txt"), "work").unwrap();
    repo.run_git_in(&staged, &["add", "new.txt"]);
    std::fs::remove_file(staged.join(".git")).unwrap();

    let bisecting = repo.root_path().parent().unwrap().join("repo.bisecting");
    repo.run_git(&[
        "worktree",
        "add",
        "--detach",
        bisecting.to_str().unwrap(),
        "HEAD",
    ]);
    repo.run_git_in(&bisecting, &["bisect", "start"]);
    std::fs::remove_dir_all(&bisecting).unwrap();

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--yes",
            "--min-age=0s",
            "--format=json",
            "--foreground",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "prune failed\nstderr:\n{stderr}");

    let items: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let branches: Vec<_> = items.iter().map(|item| item["branch"].as_str()).collect();
    assert_eq!(branches, [Some("merged")], "stderr:\n{stderr}");
    let list = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert_eq!(
        list.matches("prunable").count(),
        2,
        "the entries holding work should stay registered; worktrees:\n{list}"
    );
}

/// Min-age check passes when worktrees are old enough.
///
/// Uses a far-future epoch (2030) so real worktrees (created at the current
/// time) appear years old, passing the default 1d min-age. This exercises the
/// age fall-through path that `--min-age=0s` bypasses entirely.
#[rstest]
fn test_prune_min_age_passes(mut repo: TestRepo) {
    repo.commit("initial");

    repo.add_worktree("old-merged");

    // Far-future epoch: worktrees appear years old
    let mut cmd = make_snapshot_cmd(&repo, "step", &["prune", "--dry-run"], None);
    cmd.env("WORKTRUNK_TEST_EPOCH", "1893456000"); // 2030-01-01

    assert_cmd_snapshot!(cmd);
}

/// Prune skips worktrees with uncommitted changes even when the user's status
/// display preference hides the only untracked file.
#[rstest]
fn test_prune_skips_dirty(mut repo: TestRepo) {
    repo.commit("initial");
    repo.run_git(&["config", "status.showUntrackedFiles", "no"]);

    // Merged worktree with an untracked file hidden from bare status.
    let wt_path = repo.add_worktree("dirty-merged");
    std::fs::write(wt_path.join("scratch.txt"), "wip").unwrap();
    let status = repo
        .git_command()
        .args(["status", "--porcelain"])
        .current_dir(&wt_path)
        .run()
        .unwrap();
    assert!(
        status.stdout.is_empty(),
        "the fixture must demonstrate that the user setting hides the file"
    );

    // Clean merged worktree — should be pruned
    repo.add_worktree("clean-merged");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--yes", "--min-age=0s"],
        None
    ));

    // Dirty worktree still exists
    assert!(wt_path.exists(), "Dirty worktree should be skipped");
    assert_eq!(
        std::fs::read_to_string(wt_path.join("scratch.txt")).unwrap(),
        "wip",
        "the hidden untracked file must remain recoverable"
    );

    // Clean worktree removed (non-current — no placeholder)
    let clean_path = repo.root_path().parent().unwrap().join("repo.clean-merged");
    assert!(
        !clean_path.exists(),
        "Clean worktree should be fully removed"
    );
}

/// Dry-run with mixed worktrees + orphan branches shows both counts.
///
/// Exercises the "N worktrees, M branches would be removed (dry run)" path
/// where the summary must distinguish worktree candidates from branch-only
/// candidates.
#[rstest]
fn test_prune_dry_run_mixed_worktrees_and_branches(mut repo: TestRepo) {
    repo.commit("initial");

    // Two worktrees at same commit as main (integrated)
    repo.add_worktree("merged-a");
    repo.add_worktree("merged-b");

    // One orphan branch (integrated, no worktree)
    repo.create_branch("orphan-integrated");

    // Far-future epoch so everything passes the age guard
    let mut cmd = make_snapshot_cmd(&repo, "step", &["prune", "--dry-run"], None);
    cmd.env("WORKTRUNK_TEST_EPOCH", "1893456000"); // 2030-01-01

    assert_cmd_snapshot!(cmd);
}

/// Prune works when the current worktree is mid-rebase.
///
/// During an interactive rebase, the worktree is in detached HEAD state.
/// `git branch --format=%(refname:lstrip=2)` includes a synthetic entry like
/// `(no branch, rebasing feature)` which isn't a valid ref. The orphan branch
/// scan must not pass this to `integration_reason`.
#[rstest]
fn test_prune_during_rebase(mut repo: TestRepo) {
    repo.commit("initial");

    // Create a merged worktree (same commit as main)
    repo.add_worktree("merged-wt");

    // Create a feature worktree with commits to rebase
    let feature_path = repo.add_worktree_with_commit("rebasing", "r.txt", "v1", "commit 1");
    repo.commit_in_worktree(&feature_path, "r.txt", "v2", "commit 2");

    // Start an interactive rebase that pauses (exec false fails)
    let git_status = repo
        .git_command()
        .args(["rebase", "-i", "--exec", "false", "main"])
        .current_dir(&feature_path)
        .env("GIT_SEQUENCE_EDITOR", "true")
        .run()
        .unwrap();
    // The rebase should pause (exec false fails), leaving us in rebase state
    assert!(!git_status.status.success(), "rebase should be paused");

    // Run prune from the rebasing worktree — should succeed, not error on
    // "(no branch, rebasing ...)" being used as a git revision
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--yes", "--min-age=0s"],
        Some(&feature_path)
    ));
}

/// A clean worktree partway through a git operation can sit on an integrated
/// commit: a rebase paused before its first pick is at the default branch's
/// tip, and a bisect checks out ancestors of it. Prune keeps both, since
/// removing them takes the rebase's todo list or the bisect log along.
#[rstest]
fn test_prune_skips_operation_in_progress(mut repo: TestRepo) {
    let good = repo.git_output(&["rev-parse", "HEAD"]);
    repo.commit("middle");
    repo.commit("latest");

    let rebasing = repo.add_worktree_with_commit("rebasing", "r.txt", "v1", "unmerged");
    let rebase = repo
        .git_command()
        .args(["rebase", "-i", "main"])
        .current_dir(&rebasing)
        .env("GIT_SEQUENCE_EDITOR", "echo break >")
        .run()
        .unwrap();
    assert!(
        rebase.status.success(),
        "the rebase should pause at `break`"
    );
    let bisecting = repo.add_worktree_with_commit("bisecting", "b.txt", "v1", "unmerged");
    repo.run_git_in(&bisecting, &["bisect", "start", "main", &good]);
    let merged = repo.add_worktree("merged");

    let tip = repo.git_output(&["rev-parse", "main"]);
    for path in [&rebasing, &bisecting] {
        let head = repo
            .git_command()
            .args(["rev-list", "--count", "HEAD", &format!("^{tip}")])
            .current_dir(path)
            .run()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&head.stdout).trim(),
            "0",
            "HEAD should look integrated in {}",
            path.display()
        );
    }

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--yes",
            "--min-age=0s",
            "--format=json",
            "--foreground",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "prune failed\nstderr:\n{stderr}");

    let items: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let branches: Vec<_> = items.iter().map(|item| item["branch"].as_str()).collect();
    assert_eq!(branches, [Some("merged")], "stderr:\n{stderr}");
    assert!(rebasing.exists(), "the paused rebase should stay");
    assert!(bisecting.exists(), "the bisect should stay");
    assert!(!merged.exists());
}

/// The worktree list doesn't name the branch being bisected, so it looks like one
/// without a worktree. Prune keeps the branch, as `git branch -d` does: `git
/// bisect reset` returns to it, even once the worktree has switched to another
/// branch or its directory has gone for a while.
#[rstest]
#[case::bisecting("bisecting")]
#[case::switched_since("switched")]
#[case::directory_gone("gone")]
fn test_prune_keeps_branch_being_bisected(mut repo: TestRepo, #[case] state: &str) {
    let good = repo.git_output(&["rev-parse", "HEAD"]);
    repo.commit("middle");
    repo.commit("latest");
    let bisecting = repo.add_worktree("bisecting");
    repo.run_git_in(&bisecting, &["bisect", "start", "HEAD", &good]);
    let away = bisecting.with_file_name("away");
    match state {
        "switched" => repo.run_git_in(&bisecting, &["switch", "-c", "other"]),
        "gone" => std::fs::rename(&bisecting, &away).unwrap(),
        _ => {}
    }
    repo.run_git(&["branch", "merged"]);

    let output = repo
        .wt_command()
        .args(["step", "prune", "--yes", "--min-age=0s", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let items: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let branches: Vec<_> = items.iter().map(|item| item["branch"].as_str()).collect();
    assert_eq!(branches, [Some("merged")]);

    if state == "gone" {
        std::fs::rename(&away, &bisecting).unwrap();
    }
    repo.run_git_in(&bisecting, &["bisect", "reset"]);
}

/// `git rebase --update-refs` moves the branches stacked under the one it
/// rebases when it finishes, and the worktree list doesn't name those either.
/// The stray file is one `git worktree list` ignores.
#[rstest]
fn test_prune_keeps_branch_a_rebase_will_update(mut repo: TestRepo) {
    let stacked = repo.add_worktree_with_commit("lower", "a.txt", "a", "a");
    repo.commit_in_worktree(&stacked, "b.txt", "b", "b");
    repo.run_git_in(&stacked, &["switch", "-c", "upper"]);
    repo.commit_in_worktree(&stacked, "c.txt", "c", "c");
    repo.run_git(&["merge", "--squash", "lower"]);
    repo.run_git(&["commit", "-m", "squash lower"]);
    let rebase = repo
        .git_command()
        .args(["rebase", "-i", "--update-refs", "--exec", "false", "main"])
        .current_dir(&stacked)
        .env("GIT_SEQUENCE_EDITOR", "true")
        .run()
        .unwrap();
    assert!(!rebase.status.success(), "the rebase should be paused");
    std::fs::write(repo.root_path().join(".git/worktrees/.DS_Store"), "").unwrap();
    repo.run_git(&["branch", "merged"]);

    let output = repo
        .wt_command()
        .args(["step", "prune", "--yes", "--min-age=0s", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let items: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let branches: Vec<_> = items.iter().map(|item| item["branch"].as_str()).collect();
    assert_eq!(branches, [Some("merged")]);
}

/// Stale candidate + young worktrees: shows both the candidate and skipped count.
///
/// A stale worktree (directory deleted) bypasses the age check because it goes
/// through the `is_prunable()` path. A regular merged worktree with the default
/// epoch appears young and is skipped. This exercises the "N skipped" message
/// alongside candidates (lines that require both skipped_young > 0 and
/// non-empty candidates).
#[rstest]
fn test_prune_stale_plus_young(mut repo: TestRepo) {
    repo.commit("initial");

    // Stale worktree: directory deleted, but git metadata remains → candidate
    let wt_path = repo.add_worktree("stale-branch");
    std::fs::remove_dir_all(&wt_path).unwrap();

    // Regular merged worktree: with default epoch it appears "young"
    repo.add_worktree("young-branch");

    // Orphan branch (no worktree) at HEAD: integrated but appears young
    repo.create_branch("young-orphan");

    // Epoch 30 minutes after GIT_COMMITTER_DATE → orphan branch appears 30min old, < 1d
    let mut cmd = make_snapshot_cmd(&repo, "step", &["prune", "--dry-run"], None);
    cmd.env("WORKTRUNK_TEST_EPOCH", "1735691400");
    assert_cmd_snapshot!(cmd);
}

/// Non-dry-run variant of `test_prune_stale_plus_young`: exercises the skipped_young
/// message in the non-dry-run removal path.
#[rstest]
fn test_prune_stale_plus_young_non_dry_run(mut repo: TestRepo) {
    repo.commit("initial");

    // Stale worktree: directory deleted, but git metadata remains → candidate
    let wt_path = repo.add_worktree("stale-branch");
    std::fs::remove_dir_all(&wt_path).unwrap();

    // Regular merged worktree: with default epoch it appears "young"
    repo.add_worktree("young-branch");

    // Default min-age (1d) — young-branch is skipped, stale-branch is removed
    let mut cmd = make_snapshot_cmd(&repo, "step", &["prune", "--yes"], None);
    cmd.env("RAYON_NUM_THREADS", "1"); // deterministic output order
    assert_cmd_snapshot!(cmd);
}

/// Prune detects squash-merged branches when target later modified the same files (#1818).
///
/// When `git merge-tree --write-tree` conflicts because the branch and target both
/// changed the same files, the patch-id fallback detects the squash merge.
#[rstest]
fn test_prune_squash_merged_same_files_modified(mut repo: TestRepo) {
    repo.commit("initial");

    // Create worktree, make changes to a file
    let wt_path = repo.add_worktree("feature-squash");
    std::fs::write(wt_path.join("shared.txt"), "feature content").unwrap();
    repo.run_git_in(&wt_path, &["add", "shared.txt"]);
    repo.run_git_in(&wt_path, &["commit", "-m", "Add feature"]);

    // Back on main: simulate squash merge (same content), then advance the same file
    std::fs::write(repo.root_path().join("shared.txt"), "feature content").unwrap();
    repo.run_git(&["add", "shared.txt"]);
    repo.run_git(&["commit", "-m", "Squash merge feature"]);

    std::fs::write(
        repo.root_path().join("shared.txt"),
        "feature content\nmore main changes",
    )
    .unwrap();
    repo.run_git(&["add", "shared.txt"]);
    repo.run_git(&["commit", "-m", "Advance same file on main"]);

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--dry-run", "--min-age=0s"],
        None
    ));
}

/// Default branch without a worktree should not be pruned despite being
/// trivially "integrated" into itself (tautological SameCommit).
#[test]
fn test_prune_skips_default_branch_orphan() {
    use crate::common::TestRepoBase;

    let test = BareRepoTest::new();

    // Create main worktree with a commit, then remove it so main becomes orphan
    let main_wt = test.create_worktree("main", "main");
    test.commit_in(&main_wt, "initial commit");
    std::fs::remove_dir_all(&main_wt).unwrap();
    test.git_command(test.bare_repo_path())
        .args(["worktree", "prune"])
        .run()
        .unwrap();

    // Create a feature branch (integrated, at same commit as main)
    let feature_wt = test.create_worktree("feature", "feature");

    let settings = setup_temp_snapshot_settings(test.temp_path());
    settings.bind(|| {
        let mut cmd = test.wt_command();
        cmd.args(["step", "prune", "--yes"])
            .current_dir(&feature_wt)
            // Far-future epoch: branches appear old enough to pass min-age guard
            .env("WORKTRUNK_TEST_EPOCH", "1893456000");

        assert_cmd_snapshot!("prune_skips_default_branch_orphan", cmd);
    });

    // Verify main branch still exists
    let output = test
        .git_command(test.bare_repo_path())
        .args(["branch", "--list", "main"])
        .run()
        .unwrap();
    let branches = String::from_utf8_lossy(&output.stdout);
    assert!(
        branches.contains("main"),
        "Default branch 'main' should not have been pruned"
    );
}

// ============================================================================
// --format=json
// ============================================================================

#[rstest]
fn test_prune_dry_run_json(mut repo: TestRepo) {
    repo.commit("initial");
    repo.add_worktree("merged-a");

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--dry-run",
            "--min-age=0s",
            "--format=json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());

    let mut settings = insta::Settings::clone_current();
    settings.add_filter(r#""path": "[^"]*""#, r#""path": "<PATH>""#);
    settings.bind(|| {
        assert_snapshot!(String::from_utf8_lossy(&output.stdout));
    });
}

#[rstest]
fn test_prune_dry_run_json_empty(mut repo: TestRepo) {
    repo.commit("initial");
    repo.add_worktree_with_commit("feature", "f.txt", "content", "feature commit");

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--dry-run",
            "--min-age=0s",
            "--format=json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_snapshot!(String::from_utf8_lossy(&output.stdout), @"[]");
}

#[rstest]
fn test_prune_json_actual_removal(mut repo: TestRepo) {
    repo.commit("initial");
    repo.add_worktree("merged-a");

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--min-age=0s",
            "--format=json",
            "--yes",
            "--foreground",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());

    let mut settings = insta::Settings::clone_current();
    settings.add_filter(r#""path": "[^"]*""#, r#""path": "<PATH>""#);
    settings.bind(|| {
        assert_snapshot!(String::from_utf8_lossy(&output.stdout));
    });
}

#[cfg(not(target_os = "windows"))]
#[rstest]
fn test_prune_dry_run_json_current_worktree(mut repo: TestRepo) {
    repo.commit("initial");
    let wt_path = repo.add_worktree("current-merged");

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--dry-run",
            "--min-age=0s",
            "--format=json",
        ])
        .current_dir(&wt_path)
        .output()
        .unwrap();
    assert!(output.status.success());

    let mut settings = insta::Settings::clone_current();
    settings.add_filter(r#""path": "[^"]*""#, r#""path": "<PATH>""#);
    settings.bind(|| {
        assert_snapshot!(String::from_utf8_lossy(&output.stdout));
    });
}

#[rstest]
fn test_prune_dry_run_json_orphan_branch(repo: TestRepo) {
    repo.commit("initial");
    // Orphan branch: integrated but no worktree
    repo.create_branch("orphan-integrated");

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--dry-run",
            "--min-age=0s",
            "--format=json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());

    assert_snapshot!(String::from_utf8_lossy(&output.stdout));
}

#[cfg(not(target_os = "windows"))]
#[rstest]
fn test_prune_json_current_worktree(mut repo: TestRepo) {
    repo.commit("initial");
    let wt_path = repo.add_worktree("current-merged");

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--min-age=0s",
            "--format=json",
            "--yes",
            "--foreground",
        ])
        .current_dir(&wt_path)
        .output()
        .unwrap();
    assert!(output.status.success());

    let mut settings = insta::Settings::clone_current();
    settings.add_filter(r#""path": "[^"]*""#, r#""path": "<PATH>""#);
    settings.bind(|| {
        assert_snapshot!(String::from_utf8_lossy(&output.stdout));
    });
}

/// Current-worktree removal runs after the workers finish. A branch lock at
/// that point must report both the earlier removal and the removed checkout.
#[cfg(unix)]
#[rstest]
#[case::foreground(true)]
#[case::background(false)]
fn test_prune_json_current_branch_failure_retains_removals(
    mut repo: TestRepo,
    #[case] foreground: bool,
) {
    repo.commit("initial");
    let original_worktrees = repo.git_output(&["worktree", "list", "--porcelain"]);
    repo.create_branch("earlier-merged");
    let current = repo.add_worktree("current-merged");
    std::fs::write(
        repo.root_path().join(".git/refs/heads/current-merged.lock"),
        "locked",
    )
    .unwrap();

    let mut command = repo.wt_command();
    command
        .current_dir(&current)
        .args(["step", "prune", "--min-age=0s", "--format=json", "--yes"]);
    if foreground {
        command.arg("--foreground");
    }
    let output = command.output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let removed = result.as_array().unwrap();
    assert_eq!(removed.len(), 2, "{result}");
    assert_eq!(removed[0]["branch"], "earlier-merged");
    assert_eq!(removed[0]["branch_outcome"], "deleted");
    assert_eq!(removed[1]["branch"], "current-merged");
    assert_eq!(removed[1]["kind"], "current");
    assert_eq!(removed[1]["branch_outcome"], "retained_failed");
    assert!(String::from_utf8_lossy(&output.stderr).contains("lock"));
    assert_eq!(
        repo.git_output(&["worktree", "list", "--porcelain"]),
        original_worktrees
    );
    let branches = repo.git_output(&["branch", "--format=%(refname:short)"]);
    assert!(branches.lines().any(|branch| branch == "current-merged"));
    assert!(!branches.lines().any(|branch| branch == "earlier-merged"));
}

#[rstest]
fn test_prune_json_orphan_branch(repo: TestRepo) {
    repo.commit("initial");
    repo.create_branch("orphan-integrated");

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--min-age=0s",
            "--format=json",
            "--yes",
            "--foreground",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());

    assert_snapshot!(String::from_utf8_lossy(&output.stdout));
}

/// Regression: `wt step prune` ORs over local AND upstream like `wt remove` /
/// `wt list`. A worktree merged into LOCAL `main` must still be pruned when
/// `main` and `origin/main` have diverged. Mirrors
/// `test_remove_merged_locally_when_upstream_diverged` in `remove.rs`.
#[rstest]
fn test_prune_locally_merged_when_upstream_diverged(#[from(repo_with_remote)] mut repo: TestRepo) {
    let remote_path = repo.remote_path().unwrap().to_path_buf();

    // Advance origin/main with a remote-only commit so local and upstream diverge.
    let github_sim = repo.home_path().join("github-sim-prune-local-merge");
    repo.run_git_in(
        repo.home_path(),
        &[
            "clone",
            remote_path.to_str().unwrap(),
            "github-sim-prune-local-merge",
        ],
    );
    std::fs::write(github_sim.join("remote-only.txt"), "remote only").unwrap();
    repo.run_git_in(&github_sim, &["add", "remote-only.txt"]);
    repo.run_git_in(&github_sim, &["commit", "-m", "Remote-only main commit"]);
    repo.run_git_in(&github_sim, &["push", "origin", "main"]);

    // Merge a feature into local main so local main contains the feature commit.
    repo.add_worktree("feature-prune-local");
    let feature_path = repo.worktree_path("feature-prune-local");
    std::fs::write(feature_path.join("feature.txt"), "feature").unwrap();
    repo.run_git_in(feature_path, &["add", "feature.txt"]);
    repo.run_git_in(feature_path, &["commit", "-m", "Add feature"]);
    repo.run_git(&[
        "merge",
        "--no-ff",
        "-m",
        "Merge feature",
        "feature-prune-local",
    ]);

    repo.run_git(&["fetch", "origin"]);

    let local_main = repo.git_output(&["rev-parse", "main"]);
    let origin_main = repo.git_output(&["rev-parse", "origin/main"]);
    assert_ne!(
        local_main, origin_main,
        "main and origin/main should differ"
    );
    assert!(
        !repo
            .git_command()
            .args(["merge-base", "--is-ancestor", "main", "origin/main"])
            .run()
            .unwrap()
            .status
            .success(),
        "local main must not be an ancestor of origin/main",
    );
    assert!(
        !repo
            .git_command()
            .args(["merge-base", "--is-ancestor", "origin/main", "main"])
            .run()
            .unwrap()
            .status
            .success(),
        "origin/main must not be an ancestor of local main",
    );

    let output = make_snapshot_cmd(&repo, "step", &["prune", "--yes", "--min-age=0s"], None)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();

    assert!(
        output.status.success(),
        "prune should succeed\nstderr:\n{stderr}",
    );

    let worktree_path = repo
        .root_path()
        .parent()
        .unwrap()
        .join("repo.feature-prune-local");
    assert!(
        !worktree_path.exists(),
        "locally-merged worktree should be pruned even when origin/main has diverged\nstderr:\n{stderr}",
    );

    let branch_still_exists = repo
        .git_command()
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/heads/feature-prune-local",
        ])
        .run()
        .unwrap()
        .status
        .success();
    assert!(
        !branch_still_exists,
        "locally-merged branch should be deleted alongside its worktree\nstderr:\n{stderr}",
    );
}

/// Regression companion: a worktree squash-merged on `origin/main` is pruned
/// when local `main` has its own unique commits. Mirrors
/// `test_remove_squash_merged_on_remote_when_local_main_diverged`.
#[rstest]
fn test_prune_squash_merged_on_remote_when_local_diverged(
    #[from(repo_with_remote)] mut repo: TestRepo,
) {
    let remote_path = repo.remote_path().unwrap().to_path_buf();

    // Build, push, and remote-squash-merge a feature branch.
    repo.add_worktree("feature-prune-remote-squash");
    let feature_path = repo.worktree_path("feature-prune-remote-squash");
    std::fs::write(feature_path.join("feature-remote.txt"), "initial").unwrap();
    repo.run_git_in(feature_path, &["add", "feature-remote.txt"]);
    repo.run_git_in(feature_path, &["commit", "-m", "Add feature"]);
    std::fs::write(feature_path.join("feature-remote.txt"), "final").unwrap();
    repo.run_git_in(feature_path, &["add", "feature-remote.txt"]);
    repo.run_git_in(feature_path, &["commit", "-m", "Finalize feature"]);
    repo.run_git_in(
        feature_path,
        &["push", "-u", "origin", "feature-prune-remote-squash"],
    );

    let github_sim = repo.home_path().join("github-sim-prune-remote-squash");
    repo.run_git_in(
        repo.home_path(),
        &[
            "clone",
            remote_path.to_str().unwrap(),
            "github-sim-prune-remote-squash",
        ],
    );
    repo.run_git_in(
        &github_sim,
        &["merge", "--squash", "origin/feature-prune-remote-squash"],
    );
    repo.run_git_in(&github_sim, &["commit", "-m", "Add feature (#1)"]);
    repo.run_git_in(&github_sim, &["push", "origin", "main"]);

    // Fetch the remote squash; advance local main with a unique commit so local
    // and upstream diverge.
    repo.run_git(&["fetch", "origin"]);
    std::fs::write(repo.root_path().join("local-only.txt"), "local only").unwrap();
    repo.run_git(&["add", "local-only.txt"]);
    repo.run_git(&["commit", "-m", "Local-only main commit"]);

    let local_main = repo.git_output(&["rev-parse", "main"]);
    let origin_main = repo.git_output(&["rev-parse", "origin/main"]);
    assert_ne!(
        local_main, origin_main,
        "local main should diverge from origin/main"
    );

    let output = make_snapshot_cmd(&repo, "step", &["prune", "--yes", "--min-age=0s"], None)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();

    assert!(
        output.status.success(),
        "prune should succeed\nstderr:\n{stderr}",
    );

    let worktree_path = repo
        .root_path()
        .parent()
        .unwrap()
        .join("repo.feature-prune-remote-squash");
    assert!(
        !worktree_path.exists(),
        "remotely-squash-merged worktree should be pruned when local main has diverged\nstderr:\n{stderr}",
    );
}

/// Hook announcements during prune include the branch name for disambiguation
#[rstest]
fn test_prune_hook_announcements_include_branch(mut repo: TestRepo) {
    repo.commit("initial");

    // Use branch names that don't collide with the fixture's feature-a/b/c
    repo.add_worktree("merged-x");
    repo.add_worktree("merged-y");

    repo.write_test_config(
        r#"[post-remove]
cleanup = "echo done"
"#,
    );

    let mut cmd = make_snapshot_cmd(&repo, "step", &["prune", "--yes", "--min-age=0s"], None);
    cmd.env("RAYON_NUM_THREADS", "1");
    assert_cmd_snapshot!(cmd);
}

/// Branch a worktree, advance the default branch past it (so it's integrated
/// and prunable), and put a `pre-remove` hook in the invoking worktree (cwd) —
/// the config `wt step prune` resolves against. Returns the worktree path and
/// the marker file the hook writes.
fn prune_pre_remove_setup(repo: &mut TestRepo) -> (std::path::PathBuf, std::path::PathBuf) {
    use path_slash::PathExt as _;

    let wt_path = repo.add_worktree("merged");
    // Advance the default branch so `merged` is strictly an ancestor — prune
    // treats it as integrated and removable.
    repo.commit("Advance default branch");
    // The `pre-remove` hook lives in the invoking worktree (cwd), uncommitted.
    let marker = repo.root_path().join("prune-pre-remove-ran.txt");
    repo.write_project_config(&format!(
        r#"pre-remove = "echo ran > {}""#,
        marker.to_slash_lossy()
    ));
    (wt_path, marker)
}

/// `wt step prune` never prompts inline — streaming removals would deadlock
/// against a prompt. Instead a candidate whose `pre-remove` (resolved from the
/// invoking worktree's config) isn't yet approved is SKIPPED with
/// `(approval required)`, with a hint pointing at `wt config approvals add`.
/// Skipping is non-fatal — exit 0 — so other candidates with already-approved
/// (or no) hooks still get pruned.
#[rstest]
fn test_prune_pre_remove_needs_approval(mut repo: TestRepo) {
    let (wt_path, marker) = prune_pre_remove_setup(&mut repo);

    let output = repo
        .wt_command()
        .args(["step", "prune", "--foreground", "--min-age=0s"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "prune should skip the unapproved candidate, not abort; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("(approval required)"),
        "prune should report the candidate as skipped for approval; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("wt config approvals add"),
        "prune should hint at how to pre-approve; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("pre-remove: echo ran >"),
        "hint should list the unapproved template grouped by hook; stderr:\n{stderr}"
    );
    // The hint runs the path through `format_path_for_display`, so the
    // substring lands as `~/…` rather than the raw tempdir prefix.
    let wt_basename = wt_path.file_name().unwrap().to_string_lossy();
    assert!(
        stderr.contains("wt -C ~/") && stderr.contains(&format!("{wt_basename} remove")),
        "hint should offer a per-worktree `wt -C ~/…/{wt_basename} remove` alternative; stderr:\n{stderr}"
    );
    // `prune_pre_remove_setup` writes `.config/wt.toml` only in the invoking
    // worktree, so the candidate's `.config/wt.toml` doesn't exist — the
    // byte-compare flags the candidate as having different hooks on branch.
    assert!(
        stderr.contains("(different hooks on branch)"),
        "candidate without its own .config/wt.toml should be flagged as differing; stderr:\n{stderr}"
    );
    assert!(
        wt_path.exists(),
        "the worktree must not be removed when its hooks aren't approved"
    );
    assert!(
        !marker.exists(),
        "the pre-remove hook must not run without approval"
    );
}

/// Approval hints compare the effective config source: an absolute override
/// shares hooks across worktrees, while a relative override follows each root.
#[rstest]
#[case::absolute("prune_approval_absolute_project_config", true)]
#[case::relative("prune_approval_relative_project_config", false)]
fn test_prune_approval_project_config_override(
    mut repo: TestRepo,
    #[case] snapshot_name: &str,
    #[case] absolute: bool,
) {
    let wt_path = repo.add_worktree("merged");
    repo.commit("Advance default branch");
    let config_name = "shared-hooks.toml";
    let config_path = repo.root_path().join(config_name);
    std::fs::write(&config_path, "pre-remove = \"exit 89\"\n").unwrap();
    let override_path = if absolute {
        config_path
    } else {
        config_name.into()
    };

    let mut cmd = make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--foreground", "--min-age=0s"],
        None,
    );
    cmd.env("WORKTRUNK_PROJECT_CONFIG_PATH", override_path);
    assert_cmd_snapshot!(snapshot_name, cmd);
    assert!(
        wt_path.exists(),
        "the unapproved worktree must remain in place"
    );
}

/// An unmerged worktree is outside prune's removal set, so the `pre-remove` it
/// would run is never part of the approval gate.
#[rstest]
fn test_prune_unmerged_pre_remove_is_not_approved(mut repo: TestRepo) {
    repo.write_project_config(r#"pre-remove = "echo unmerged pre-remove""#);
    repo.commit("Add pre-remove hook");
    let wt_path = repo.add_worktree_with_commit(
        "unmerged-with-hook",
        "unmerged.txt",
        "content",
        "unmerged commit",
    );

    let output = repo
        .wt_command()
        .args(["step", "prune", "--foreground", "--min-age=0s"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "prune should not gate on an unmerged worktree's pre-remove; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("No merged worktrees to remove"),
        "prune should report no removable worktrees; stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("approval required"),
        "unmerged pre-remove must not be requested for approval; stderr:\n{stderr}"
    );
    assert!(wt_path.exists(), "unmerged worktree should remain");
}

/// Removing only non-current worktrees does not switch directories, so the
/// primary worktree's `post-switch` is outside prune's approval gate.
#[rstest]
fn test_prune_non_current_removal_does_not_approve_post_switch(mut repo: TestRepo) {
    repo.write_project_config(r#"post-switch = "echo primary post-switch""#);
    repo.commit("Add post-switch hook");
    let wt_path = repo.add_worktree("merged-no-current");

    let output = repo
        .wt_command()
        .args(["step", "prune", "--foreground", "--min-age=0s"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "prune should not gate on post-switch for non-current removals; stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("approval required"),
        "primary post-switch must not be requested for approval; stderr:\n{stderr}"
    );
    assert!(
        !wt_path.exists(),
        "the merged non-current worktree should be removed"
    );
}

/// With `--yes`, `wt step prune` runs the `pre-remove` hook from the invoking
/// worktree's `.config/wt.toml` for each pruned worktree.
#[rstest]
fn test_prune_runs_pre_remove_hook(mut repo: TestRepo) {
    use crate::common::wait_for_file_content;

    let (wt_path, marker) = prune_pre_remove_setup(&mut repo);

    let output = repo
        .wt_command()
        .args(["step", "prune", "--foreground", "--yes", "--min-age=0s"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt step prune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    wait_for_file_content(&marker);
    assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "ran");
    assert!(!wt_path.exists(), "the merged worktree should be removed");
}

/// A declined orphan deletion removed nothing, so nothing is counted.
///
/// The scan selects both `carrier` (worktree, integrated) and `orphan`
/// (branch-only, integrated). `carrier`'s `pre-remove` hook then points
/// `orphan` at a commit main doesn't contain, so when the worker reaches
/// `orphan`, the SafeDelete re-check declines — and a candidate that removed
/// nothing must not appear in the summary as either "1 branch" (the plan's
/// intent) or "1 worktree" (the fate-counting of a stale entry it never had).
///
/// `RAYON_NUM_THREADS=1` makes the ordering causal, not raced: the serial
/// scan queues `carrier` (worktree entries precede orphans in `check_items`)
/// before `orphan`, and the single FIFO worker runs `carrier`'s removal — the
/// hook — before `orphan`'s deletion.
#[rstest]
fn test_prune_excludes_declined_orphan_deletion_from_summary(mut repo: TestRepo) {
    let carrier_wt = repo.add_worktree("carrier");
    repo.run_git(&["branch", "orphan"]);
    // Advance the default branch so both are ancestors — integrated at scan.
    repo.commit("Advance default branch");
    // Runs in `carrier`: commit a file, hand that commit to `orphan`, then
    // step `carrier` back to its integrated tip with a clean tree.
    repo.write_project_config(
        r#"pre-remove = "printf raced > raced.txt && git add raced.txt && git commit -m raced && git update-ref refs/heads/orphan HEAD && git reset --hard HEAD~1""#,
    );

    let mut cmd = repo.wt_command();
    cmd.args(["step", "prune", "--foreground", "--yes", "--min-age=0s"])
        .env("RAYON_NUM_THREADS", "1");
    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "prune should succeed:\n{stderr}");

    // The exact line, so a counted orphan fails whichever way it's counted:
    // as its plan's intent ("…, 1 branch") or as a phantom worktree
    // ("…, 1 worktree").
    assert!(
        stderr.contains("Pruned 1 worktree & branch\n"),
        "the summary must count only carrier; the no-op orphan contributes nothing:\n{stderr}",
    );
    assert!(!carrier_wt.exists(), "carrier should be removed");
    repo.run_git(&["rev-parse", "--verify", "refs/heads/orphan"]);
    let tip = repo.git_output(&["show", "--format=", "--name-only", "refs/heads/orphan"]);
    assert!(
        tip.lines().any(|line| line == "raced.txt"),
        "the hook's commit must be orphan's tip, or the divergence never happened:\n{tip}",
    );
}

/// The summary counts the executed outcome, not the scan-time plan.
///
/// The scan selects `merged` as integrated and plans to take its branch with
/// it. Its `pre-remove` hook then commits, so the SafeDelete re-check against
/// fresh refs declines and only the worktree goes. Counting the plan would
/// announce a branch the run left standing.
#[rstest]
fn test_prune_summary_counts_declined_deletion_as_worktree_only(mut repo: TestRepo) {
    let wt_path = repo.add_worktree("merged");
    // Advance the default branch so `merged` is an ancestor — prune's scan
    // treats it as integrated and plans to delete the branch too.
    repo.commit("Advance default branch");
    // Runs in the worktree being removed and leaves it clean, so the removal
    // still succeeds while the branch it was going to delete has moved on.
    repo.write_project_config(
        r#"pre-remove = "printf raced > raced.txt && git add raced.txt && git commit -m raced""#,
    );

    let output = repo
        .wt_command()
        .args(["step", "prune", "--foreground", "--yes", "--min-age=0s"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "prune should succeed:\n{stderr}");

    assert!(
        stderr.contains("Pruned 1 worktree") && !stderr.contains("worktree & branch"),
        "summary must count the worktree alone, not the branch prune kept:\n{stderr}",
    );
    assert!(!wt_path.exists(), "the merged worktree should be removed");
    repo.run_git(&["rev-parse", "--verify", "refs/heads/merged"]);
    let tip = repo.git_output(&["show", "--format=", "--name-only", "refs/heads/merged"]);
    assert!(
        tip.lines().any(|line| line == "raced.txt"),
        "the hook's commit must be the branch tip, or the divergence never happened:\n{tip}",
    );
}

/// Canary for `wt step prune` removals overlapping `.git/config` readers,
/// and regression test for synchronous fallback completion.
///
/// Prune's hook-free removals — the rename-failure fallback included — run
/// concurrently with the parallel `integration_reason` readers. That is safe
/// because the chain's branch deletion is a CAS `git update-ref -d`, which never
/// rewrites `.git/config`, and prune removes the deleted branches' config
/// sections once the readers are done; a deletion mechanism that rewrites
/// config via lockfile+rename beside them (as `git branch -D` does — the
/// original Windows race, #2801) would collide with those readers again. Each
/// branch here gets a `[branch "<name>"]` section so any such regression has a
/// section to rewrite, and the assertion watches for the Windows
/// `unable to access '.git/config'` failure.
///
/// The fallback must also complete synchronously
/// (`SynchronousForNonCurrent`): this forces it for one non-current
/// integrated worktree (by pre-blocking its staged path, like
/// `test_remove_background_fallback_on_rename_failure`) while several other
/// integrated worktrees keep the parallel fan-out running. `wt step prune`
/// cannot exit before the fallback removal and branch deletion finish — the
/// regression assertion (`blocked` worktree and branch gone the instant prune
/// returns) holds on every platform.
///
/// On Unix a `git` shim on `PATH` additionally stalls the fallback's `git
/// update-ref -d` for two seconds and records that it ran: proof prune *waits*
/// for it rather than racing ahead. The shim is Unix-only because Rust's
/// `Command` resolves a bare program name through `CreateProcess`, which
/// appends only `.exe` and never finds a `git.cmd`/`git.bat` — the same
/// reason `mock_commands` links a real `.exe` mock on Windows. Windows
/// still exercises the fallback (the pre-blocked staged path) and the
/// synchronous-completion assertion.
#[rstest]
fn test_prune_fallback_config_race_canary(mut repo: TestRepo) {
    repo.commit("initial");

    // Several integrated worktrees → a real parallel integration-check
    // fan-out. `add_worktree` puts each branch at `main` HEAD, so all are
    // same-commit integrated and will be pruned. Each branch gets a
    // `[branch "<name>"]` section so a config-rewriting deletion (a
    // regression from the CAS `update-ref -d` back toward `git branch -d`,
    // which removes the section via lockfile+rename) has a racing write to
    // make. (No remote needed: the same-commit local check yields
    // "integrated" before upstream is consulted.)
    let names: Vec<String> = (0..6).map(|i| format!("merged-canary-{i}")).collect();
    for name in &names {
        repo.add_worktree(name);
        repo.run_git(&["config", &format!("branch.{name}.remote"), "origin"]);
        repo.run_git(&[
            "config",
            &format!("branch.{name}.merge"),
            &format!("refs/heads/{name}"),
        ]);
    }

    // Force the fallback for one *non-current* worktree by pre-creating a
    // file at its computed staged path so `std::fs::rename(worktree → trash)`
    // fails. Pick one in the middle so integration checks for later refs are
    // still in flight while the fallback runs.
    let blocked = names[3].clone();
    let blocked_wt_path = repo.worktree_path(&blocked).to_path_buf();
    let trash_dir = crate::common::resolve_git_common_dir(repo.root_path()).join("wt/trash");
    std::fs::create_dir_all(&trash_dir).unwrap();
    let staged_path = trash_dir.join(format!(
        "{}-{}",
        blocked_wt_path.file_name().unwrap().to_string_lossy(),
        crate::common::TEST_EPOCH
    ));
    std::fs::write(&staged_path, "blocking file to force fallback").unwrap();

    // Parallel fan-out is the point — do NOT pin RAYON_NUM_THREADS=1.
    let mut cmd = repo.wt_command();

    // Unix only: a `git` shim that delays the fallback's branch deletion of
    // `<blocked>` by two seconds and records that it ran. Before the fix that
    // deletion ran in a detached shell, so prune could exit while the branch
    // still existed; the shim proves the fixed path waits for it.
    #[cfg(unix)]
    let branch_delete_marker = repo.home_path().join("fallback-branch-delete-started");
    #[cfg(unix)]
    {
        let git_wrapper_dir = repo.home_path().join("git-wrapper");
        std::fs::create_dir_all(&git_wrapper_dir).unwrap();
        write_delaying_git_wrapper(&git_wrapper_dir, &which::which("git").unwrap());
        crate::common::prepend_path(&mut cmd, &git_wrapper_dir);
        cmd.env("WT_PRUNE_DELAY_BRANCH", &blocked);
        cmd.env("WT_PRUNE_BRANCH_DELETE_STARTED", &branch_delete_marker);
    }

    let output = cmd
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "prune should succeed; the old Windows fallback-path race \
         failed it here with a `.git/config` permission error \
         (issue #2801).\nstderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("unable to access '.git/config'"),
        "fallback-path `.git/config` race fired — the fallback's \
         branch deletion collided with a live integration-check \
         reader (issue #2801).\nstderr:\n{stderr}"
    );
    #[cfg(unix)]
    assert!(
        branch_delete_marker.exists(),
        "delayed fallback branch deletion did not run"
    );
    assert!(
        !blocked_wt_path.exists(),
        "fallback worktree removal should finish before prune exits"
    );
    let branches = repo.git_output(&["branch", "--format=%(refname:short)"]);
    assert!(
        !branches.lines().any(|branch| branch == blocked),
        "fallback branch deletion should finish before prune exits; branches:\n{branches}"
    );
    let config = repo.git_output(&["config", "--local", "--list", "--name-only"]);
    assert!(
        !config.contains("branch.merged-canary-"),
        "prune should remove its deleted branches' config sections; config:\n{config}"
    );

    let _ = std::fs::remove_file(&staged_path);
}

/// A stale worktree entry whose metadata prune fails at execution surfaces
/// the failure rather than pretending the candidate was removed: the scan
/// records the prune in the plan (`prune_entry`), execution runs it before
/// the branch deletion, and its error fails the run — the branch survives and
/// the entry stays registered. A read-only registration directory is the
/// deterministic trigger: its files can't be unlinked. Unix-only, since the
/// trigger is a permission bit.
#[cfg(unix)]
#[rstest]
fn test_prune_surfaces_failing_metadata_prune(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    repo.commit("initial");

    // Integrated branch whose worktree directory is deleted out-of-band → a
    // stale (prunable) worktree entry, prune's `Prunable` check source.
    let wt_path = repo.add_worktree("stale-merged");
    std::fs::remove_dir_all(&wt_path).unwrap();
    // Git names a registration after its worktree directory.
    let registration = repo
        .root_path()
        .join(".git/worktrees")
        .join(wt_path.file_name().unwrap());
    assert!(registration.is_dir(), "{} missing", registration.display());
    let set_mode = |mode| {
        std::fs::set_permissions(&registration, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    set_mode(0o555);
    // Skip if running as root: euid 0 ignores DAC mode bits, so the deletion
    // would succeed. Probe with a write the mode should refuse.
    let probe = registration.join("probe");
    if std::fs::write(&probe, "").is_ok() {
        let _ = std::fs::remove_file(&probe);
        set_mode(0o755);
        eprintln!("Skipping - running with elevated privileges");
        return;
    }

    let output = repo
        .wt_command()
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .output()
        .unwrap();
    set_mode(0o755);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !output.status.success(),
        "a failing metadata prune is a failed removal, not a silent skip.\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("stale-merged"),
        "the error must name the failed candidate.\nstderr:\n{stderr}"
    );
    let list = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(
        list.contains("prunable"),
        "the failed prune must leave the entry registered; worktrees:\n{list}"
    );
    let branches = repo.git_output(&["branch", "--format=%(refname:short)"]);
    assert!(
        branches.lines().any(|branch| branch == "stale-merged"),
        "the failed candidate's branch must survive; branches:\n{branches}"
    );
}

/// A stale entry is unregistered before its branch is deleted, so it goes
/// even when the branch deletion loses its compare-and-swap: prune reports the
/// pruned entry, then the kept branch. The shim advances the ref before
/// rejecting the CAS delete, reproducing an actual branch-tip race.
#[cfg(unix)]
#[rstest]
fn test_prune_unregisters_stale_entry_when_branch_delete_races(mut repo: TestRepo) {
    repo.commit("initial");
    let wt_path = repo.add_worktree("stale-raced");
    std::fs::remove_dir_all(&wt_path).unwrap();

    let mut cmd = repo.wt_command();
    let git_wrapper_dir = repo.home_path().join("git-wrapper");
    std::fs::create_dir_all(&git_wrapper_dir).unwrap();
    write_failing_branch_delete_wrapper(&git_wrapper_dir, &which::which("git").unwrap());
    crate::common::prepend_path(&mut cmd, &git_wrapper_dir);
    cmd.env("WT_TEST_FAIL_DELETE_BRANCH", "stale-raced");
    let raced_sha = repo.git_output(&["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "raced"]);
    cmd.env(
        "WORKTRUNK_TEST_FAIL_DELETE_REPLACEMENT_SHA",
        raced_sha.trim(),
    );

    let output = cmd
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();

    assert!(output.status.success(), "prune failed\nstderr:\n{stderr}");
    assert!(
        stderr.contains("Pruned stale worktree for stale-raced")
            && stderr.contains("moved during deletion"),
        "prune should report the pruned entry and the kept branch\nstderr:\n{stderr}"
    );
    let list = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(
        !list.contains("prunable"),
        "the entry should be unregistered; worktrees:\n{list}"
    );
    let branches = repo.git_output(&["branch", "--format=%(refname:short)"]);
    assert!(
        branches.lines().any(|branch| branch == "stale-raced"),
        "the raced branch should be kept; branches:\n{branches}"
    );
}

/// `--dry-run` mutates nothing, even though the scan now plans stale entries
/// through `prepare_worktree_removal` like every other source: planning is
/// pure — the metadata prune rides the plan and only execution performs it.
/// A regression here (a mutation creeping back into planning) would make the
/// preview destructive.
#[rstest]
fn test_prune_dry_run_leaves_stale_entry_registered(mut repo: TestRepo) {
    repo.commit("initial");

    repo.add_worktree("stale-branch");
    std::fs::remove_dir_all(repo.worktree_path("stale-branch")).unwrap();

    let output = repo
        .wt_command()
        .args(["step", "prune", "--dry-run", "--min-age=0s"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("would be removed"),
        "the stale entry must be previewed as a candidate:\n{stdout}"
    );
    let list = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(
        list.contains("prunable"),
        "dry run must leave the stale entry registered; worktrees:\n{list}"
    );
    let branches = repo.git_output(&["branch", "--format=%(refname:short)"]);
    assert!(
        branches.lines().any(|branch| branch == "stale-branch"),
        "dry run must leave the branch; branches:\n{branches}"
    );
}

/// A lock held by another Git process is a deletion error, not evidence that
/// the branch moved. Both branch-only and staged-worktree deletion must report
/// the underlying failure while preserving the original branch tip.
#[rstest]
#[case::branch_only(false, false)]
#[case::worktree(true, false)]
#[case::foreground_worktree(true, true)]
fn test_prune_reports_external_packed_ref_lock(
    mut repo: TestRepo,
    #[case] worktree: bool,
    #[case] foreground: bool,
) {
    use path_slash::PathExt as _;

    repo.commit("initial");
    if worktree {
        repo.add_worktree("locked-delete");
    } else {
        repo.create_branch("locked-delete");
    }
    let expected_sha = repo.git_output(&["rev-parse", "locked-delete"]);
    repo.run_git(&["pack-refs", "--all", "--prune"]);
    repo.run_git(&["config", "core.packedRefsTimeout", "0"]);
    let common_dir = crate::common::resolve_git_common_dir(repo.root_path());
    assert!(
        std::fs::read_to_string(common_dir.join("packed-refs"))
            .unwrap()
            .contains("refs/heads/locked-delete")
    );
    assert!(!common_dir.join("refs/heads/locked-delete").exists());
    std::fs::write(common_dir.join("packed-refs.lock"), "external Git writer\n").unwrap();

    let post_remove_marker = repo.home_path().join("post-remove-ran");
    if worktree {
        repo.write_test_config(&format!(
            "post-remove = 'echo ran > {}'",
            post_remove_marker.to_slash_lossy()
        ));
    }
    let mut cmd = repo.wt_command();
    cmd.args(["step", "prune", "--yes", "--min-age=0s"]);
    if foreground {
        cmd.arg("--foreground");
    }
    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(
        !output.status.success(),
        "a real branch-deletion error must fail prune:\n{stderr}"
    );
    assert!(
        stderr.contains("packed-refs.lock") && !stderr.contains("moved during deletion"),
        "prune must report the Git error without inventing ref movement:\n{stderr}"
    );
    assert_eq!(
        repo.git_output(&["rev-parse", "locked-delete"]),
        expected_sha
    );
    assert!(common_dir.join("packed-refs.lock").exists());
    if worktree {
        assert!(!repo.worktree_path("locked-delete").exists());
        let trash_dir = common_dir.join("wt/trash");
        assert!(trash_dir.is_dir(), "the worktree must use trash staging");
        crate::common::wait_for(
            "staged worktree cleaned after branch deletion fails",
            || std::fs::read_dir(&trash_dir).unwrap().next().is_none(),
        );
        crate::common::wait_for("post-remove hook after branch deletion fails", || {
            post_remove_marker.exists()
        });
    }
}

/// Failure to schedule trash cleanup follows an already completed removal;
/// it must report the error while still launching the worktree's teardown.
#[rstest]
#[case::named(false)]
#[case::detached(true)]
fn test_removal_runs_post_remove_after_cleanup_spawn_failure(
    mut repo: TestRepo,
    #[case] detached: bool,
) {
    use path_slash::PathExt as _;

    repo.commit("initial");
    let worktree = repo.add_worktree("cleanup-error");
    if detached {
        repo.run_git(&["-C", worktree.to_str().unwrap(), "checkout", "--detach"]);
    }
    let common_dir = crate::common::resolve_git_common_dir(repo.root_path());
    let label = if detached {
        "detached"
    } else {
        "cleanup-error"
    };
    let branch_log_dir = common_dir.join("wt/logs").join(label);
    std::fs::create_dir_all(&branch_log_dir).unwrap();
    // Block only the internal cleanup log, keeping the user's hook log writable.
    std::fs::write(branch_log_dir.join("internal"), "blocked").unwrap();
    let marker = repo.home_path().join("post-remove-ran");
    repo.write_test_config(&format!(
        "post-remove = 'echo ran > {}'",
        marker.to_slash_lossy()
    ));

    let mut cmd = repo.wt_command();
    if detached {
        cmd.arg("remove").arg(&worktree).arg("--yes");
    } else {
        cmd.args(["step", "prune", "--yes", "--min-age=0s"]);
    }
    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("Failed to create log file"), "{stderr}");
    // The trash entry may already be gone: `wt remove`'s sweep starts a drain
    // under the shared log, which the blocked branch log doesn't stop.
    assert!(!worktree.exists());
    crate::common::wait_for("post-remove hook after cleanup scheduling fails", || {
        marker.exists()
    });
}

/// A checkout created by a pre-remove hook must keep its branch, even after
/// the original worktree's registration has been removed.
#[rstest]
fn test_prune_retains_branch_checked_out_during_pre_remove(mut repo: TestRepo) {
    use path_slash::PathExt as _;

    repo.commit("initial");
    let original = repo.add_worktree("hook-checkout");
    let shared = repo.home_path().join("shared-checkout");
    repo.write_test_config(&format!(
        "pre-remove = 'git worktree add --force {} hook-checkout'",
        shared.to_slash_lossy()
    ));

    let output = repo
        .wt_command()
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "{stderr}");
    assert!(!original.exists());
    assert!(shared.exists());
    assert!(
        stderr.contains("retained branch") && stderr.contains("checked out"),
        "{stderr}"
    );
    assert_eq!(
        repo.git_output(&["rev-parse", "hook-checkout"]),
        repo.git_output(&["rev-parse", "main"])
    );
}

/// Worktree staging stays concurrent, but packed branch mutations do not
/// contend on Git's shared packed-refs lock.
///
/// The shim rendezvouses at the fsmonitor stop, before either worktree is
/// staged. At deletion it holds the real packed-refs lock through an absence
/// window: a concurrent deletion reaches real Git and fails its lock attempt.
/// A serialized whole removal cannot pass the staging barrier; parallel ref
/// mutation cannot pass the final ref and contention assertions.
#[cfg(unix)]
#[rstest]
#[case::without_hooks(false)]
#[case::post_remove_only(true)]
fn test_prune_stages_concurrently_without_packed_ref_contention(
    mut repo: TestRepo,
    #[case] post_remove: bool,
) {
    use path_slash::PathExt as _;
    repo.commit("initial");

    repo.add_worktree("para-a");
    repo.add_worktree("para-b");
    repo.run_git(&["pack-refs", "--all", "--prune"]);
    repo.run_git(&["config", "core.packedRefsTimeout", "0"]);
    let common_dir = crate::common::resolve_git_common_dir(repo.root_path());
    let packed_refs = std::fs::read_to_string(common_dir.join("packed-refs")).unwrap();
    for name in ["para-a", "para-b"] {
        assert!(packed_refs.contains(&format!("refs/heads/{name}")));
        assert!(!common_dir.join("refs/heads").join(name).exists());
    }

    let hook_marker = repo.home_path().join("post-hooks");
    if post_remove {
        repo.write_test_config(&format!(
            "post-remove = 'echo {{ branch }} >> {}'",
            hook_marker.to_slash_lossy()
        ));
    }

    let mut cmd = repo.wt_command();
    // The removal pool is sized from the rayon thread count; pin it to two so
    // the barrier can resolve even on a single-core runner (the workers block
    // in subprocess waits, so two threads don't need two CPUs).
    cmd.env("RAYON_NUM_THREADS", "2");
    let git_wrapper_dir = repo.home_path().join("git-wrapper");
    std::fs::create_dir_all(&git_wrapper_dir).unwrap();
    write_barrier_git_wrapper(&git_wrapper_dir, &which::which("git").unwrap());
    crate::common::prepend_path(&mut cmd, &git_wrapper_dir);
    let barrier_dir = repo.home_path().join("barrier");
    std::fs::create_dir_all(&barrier_dir).unwrap();
    cmd.env("WT_TEST_BARRIER_DIR", &barrier_dir);
    cmd.env(
        "WORKTRUNK_TEST_PACKED_REFS_LOCK",
        common_dir.join("packed-refs.lock"),
    );
    cmd.env(
        "WORKTRUNK_TEST_REF_LOCK_WINDOW",
        worktrunk::testing::SLEEP_FOR_ABSENCE_CHECK
            .as_secs_f64()
            .to_string(),
    );

    let output = cmd
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(output.status.success(), "prune should succeed:\n{stderr}");
    for name in ["para-a", "para-b"] {
        assert!(
            barrier_dir.join(format!("started-{name}")).exists(),
            "the staging rendezvous never ran for {name}"
        );
    }
    let timeouts: Vec<String> = std::fs::read_dir(&barrier_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("timeout-"))
        .collect();
    assert!(
        timeouts.is_empty(),
        "a deletion waited out the barrier — removals ran serially: {timeouts:?}"
    );
    assert!(
        !barrier_dir.join("contended").exists(),
        "prune's branch deletions contended on packed-refs.lock:\n{stderr}"
    );
    let calls = prune_delete_calls(&git_wrapper_dir);
    for name in ["para-a", "para-b"] {
        assert!(
            calls
                .iter()
                .any(|call| call.lines().next() == Some(format!("refs/heads/{name}").as_str())),
            "the packed-ref lock shim must intercept the actual deletion of {name}"
        );
    }
    let branches = repo.git_output(&["branch", "--format=%(refname:short)"]);
    for name in ["para-a", "para-b"] {
        assert!(
            !branches.lines().any(|branch| branch == name),
            "{name} should have been deleted; branches:\n{branches}"
        );
    }
    if post_remove {
        crate::common::wait_for("both post-remove hooks", || {
            std::fs::read_to_string(&hook_marker)
                .is_ok_and(|contents| contents.lines().count() == 2)
        });
    }
}

/// Each hook waits for its peer to start: serial hook execution cannot finish
/// the rendezvous. Both worktrees must still complete their own hook before
/// removal, and branch deletion must retain its usual safe-delete behavior.
#[cfg(unix)]
#[rstest]
fn test_prune_pre_remove_hooks_run_concurrently(mut repo: TestRepo) {
    use path_slash::PathExt as _;
    use std::io::Write;
    use std::process::Stdio;

    repo.commit("initial");
    let worktrees: Vec<_> = ["parallel-a", "parallel-b"]
        .into_iter()
        .map(|name| (name, repo.add_worktree(name)))
        .collect();
    let barriers = repo.home_path().join("barriers");
    std::fs::create_dir_all(&barriers).unwrap();
    repo.write_test_config(&format!(
        r#"pre-remove = """
touch {0}/started-{{{{ branch }}}}
attempts=0
while [ ! -f {0}/started-parallel-a ] || [ ! -f {0}/started-parallel-b ]; do
  attempts=$((attempts + 1))
  if [ "$attempts" -ge 200 ]; then
    echo 'peer pre-remove hook never started' >&2
    exit 1
  fi
  sleep 0.05
done
cat > {0}/stdin-{{{{ branch }}}}
[ -e .git ] || exit 1
touch {0}/completed-{{{{ branch }}}}
""""#,
        barriers.to_slash_lossy()
    ));
    let mut child = repo
        .wt_command()
        .env("RAYON_NUM_THREADS", "2")
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"parent input must stay unread\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let branches = repo.git_output(&["branch", "--format=%(refname:short)"]);
    for (name, path) in worktrees {
        assert!(barriers.join(format!("completed-{name}")).exists());
        assert_eq!(
            std::fs::read_to_string(barriers.join(format!("stdin-{name}"))).unwrap(),
            "",
            "parallel removals must not compete for parent stdin"
        );
        assert!(!path.exists());
        assert!(!branches.lines().any(|branch| branch == name));
    }
}

/// A signal wt receives cancels the operation before the running hooks finish.
/// Release a later worktree's scan once wt has the signal, while one hook of
/// the earlier worktree is still running.
#[cfg(unix)]
#[rstest]
fn test_prune_interrupt_stops_later_parallel_removal(mut repo: TestRepo) {
    use std::os::unix::process::ExitStatusExt;

    repo.commit("initial");
    repo.add_worktree("a");
    let later = repo.add_worktree("c");
    let barriers = repo.home_path().join("barriers");
    std::fs::create_dir(&barriers).unwrap();
    let worker = repo.home_path().join("worker.py");
    std::fs::write(
        &worker,
        r#"import os, pathlib, signal, sys, time
branch, role, directory = sys.argv[1], sys.argv[2], pathlib.Path(sys.argv[3])
def wait(name):
    deadline = time.monotonic() + 15
    while not (directory / name).exists():
        if time.monotonic() > deadline:
            raise RuntimeError(name)
        time.sleep(.01)
if role == 'scan':
    (directory / 'c-scan-blocked').touch()
    wait('release-c')
elif branch == 'a' and role == 'one':
    wait('c-scan-blocked')
    wait('a-held-ready')
    os.kill(os.getppid(), signal.SIGINT)
elif branch == 'a':
    (directory / 'a-held-ready').touch()
    wait('c-scan-completed')
    # Release the rendezvous even when cancellation correctly prevents c's
    # hook. This is a watchdog, not an assertion about execution speed.
    deadline = time.monotonic() + 2
    while not (directory / 'c-started').exists() and time.monotonic() < deadline:
        time.sleep(.01)
    (directory / 'a-held-finished').touch()
else:
    (directory / 'c-started').touch()
"#,
    )
    .unwrap();
    let worker = shell_escape::unix::escape(worker.to_string_lossy());
    let barriers_arg = shell_escape::unix::escape(barriers.to_string_lossy());
    repo.write_test_config(&format!(
        r#"pre-remove = {{ one = """exec python3 {worker} {{{{ branch }}}} one {barriers_arg}""", two = """exec python3 {worker} {{{{ branch }}}} two {barriers_arg}""" }}"#
    ));
    let wrapper = repo.home_path().join("git-wrapper");
    std::fs::create_dir(&wrapper).unwrap();
    write_prune_git_wrapper(
        &wrapper,
        &which::which("git").unwrap(),
        &format!(
            r#"
case "$PWD:$1:$2" in
  *.c:status:* | *.c:--no-optional-locks:status)
    python3 {worker} c scan {barriers_arg} || exit 2
    run_git "$@"
    status=$?
    touch {barriers_arg}/c-scan-completed
    exit "$status"
    ;;
esac
"#
        ),
    );
    let mut cmd = repo.wt_command();
    crate::common::prepend_path(&mut cmd, &wrapper);
    cmd.args(["-vv", "step", "prune", "--yes", "--min-age=0s"])
        .env("RAYON_NUM_THREADS", "2")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let job = crate::common::SignalJob::spawn_command(&repo, cmd, barriers.join("release-c"));
    let trace = repo.root_path().join(".git/wt/logs/trace.jsonl");
    let received = format!("Foreground signal received:{}", nix::libc::SIGINT);
    crate::common::wait_for("wt to receive SIGINT", || {
        std::fs::read_to_string(&trace).is_ok_and(|records| records.contains(&received))
    });
    assert!(barriers.join("c-scan-blocked").exists());
    assert!(barriers.join("a-held-ready").exists());
    assert!(!barriers.join("a-held-finished").exists());
    std::fs::write(barriers.join("release-c"), "").unwrap();
    let output = job.output();
    assert_eq!(
        output.status.signal(),
        Some(nix::libc::SIGINT),
        "{output:?}"
    );
    assert!(barriers.join("c-scan-completed").exists());
    assert!(!barriers.join("c-started").exists(), "{output:?}");
    assert!(
        later.exists(),
        "cancelled prune must retain the later worktree"
    );
    assert!(
        repo.git_output(&["branch", "--format=%(refname:short)"])
            .lines()
            .any(|branch| branch == "c")
    );
}

/// Rendering retains an earlier ordinary failure even when wt receives a signal
/// while a sibling's hook still runs, which determines the native exit status.
#[cfg(unix)]
#[rstest]
#[case::ordinary(false)]
#[case::later_interrupt(true)]
fn test_prune_preserves_failure_diagnostic_after_sibling_interrupt(
    mut repo: TestRepo,
    #[case] interrupt: bool,
) {
    use std::os::unix::process::ExitStatusExt;
    use worktrunk::trace::{TraceEntryKind, parse_lines};

    repo.commit("initial");
    let failed = repo.add_worktree("a");
    repo.add_worktree("b");
    let barriers = repo.home_path().join("barriers");
    std::fs::create_dir(&barriers).unwrap();
    let worker = repo.home_path().join("worker.py");
    std::fs::write(
        &worker,
        r#"import os, pathlib, signal, sys, time
branch, role, directory = sys.argv[1], sys.argv[2], pathlib.Path(sys.argv[3])
def wait(name):
    deadline = time.monotonic() + 15
    while not (directory / name).exists():
        if time.monotonic() > deadline:
            raise RuntimeError(name)
        time.sleep(.01)
if branch == 'a' and role == 'one':
    wait('b-one-ready')
    wait('b-two-ready')
    print('a: important refusal', file=sys.stderr)
    sys.exit(3)
elif branch == 'b' and role == 'two':
    (directory / 'b-two-ready').touch()
elif branch == 'b':
    (directory / 'b-one-ready').touch()
    wait('release-b')
    if sys.argv[4] == 'interrupt':
        os.kill(os.getppid(), signal.SIGINT)
"#,
    )
    .unwrap();
    let worker = shell_escape::unix::escape(worker.to_string_lossy());
    let barriers_arg = shell_escape::unix::escape(barriers.to_string_lossy());
    let mode = if interrupt { "interrupt" } else { "success" };
    repo.write_test_config(&format!(
        r#"pre-remove = {{ one = """exec python3 {worker} {{{{ branch }}}} one {barriers_arg} {mode}""", two = """exec python3 {worker} {{{{ branch }}}} two {barriers_arg} {mode}""" }}"#
    ));
    let mut cmd = repo.wt_command();
    cmd.args(["-vv", "step", "prune", "--yes", "--min-age=0s"])
        .env("RAYON_NUM_THREADS", "2")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let job = crate::common::SignalJob::spawn_command(&repo, cmd, barriers.join("release-b"));
    let trace = repo.root_path().join(".git/wt/logs/trace.jsonl");
    crate::common::wait_for("first prune removal's complete failure", || {
        std::fs::read_to_string(&trace).is_ok_and(|records| {
            parse_lines(&records).into_iter().any(|entry| {
                matches!(entry.kind, TraceEntryKind::Span { name, .. } if name == "prune-remove:a")
            })
        })
    });
    assert!(barriers.join("b-one-ready").exists());
    assert!(barriers.join("b-two-ready").exists());
    std::fs::write(barriers.join("release-b"), "").unwrap();
    let output = job.output();
    if interrupt {
        assert_eq!(
            output.status.signal(),
            Some(nix::libc::SIGINT),
            "{output:?}"
        );
    } else {
        assert_eq!(output.status.code(), Some(4), "{output:?}");
    }
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(stderr.contains("a: important refusal"), "{stderr}");
    assert!(
        stderr.contains("pre-remove user:one failed (exit code 3)"),
        "{stderr}"
    );
    assert!(
        stderr.contains("To skip pre-remove hooks, re-run with --no-hooks"),
        "{stderr}"
    );
    assert!(failed.exists());
}

/// An earlier hook failure owns the diagnostic and exit status when a Git
/// command of a removal already running then fails too.
#[cfg(unix)]
#[rstest]
fn test_prune_preserves_prior_failure_after_captured_git_error(mut repo: TestRepo) {
    use worktrunk::trace::{TraceEntryKind, parse_lines};

    repo.commit("initial");
    let failed = repo.add_worktree("a");
    repo.add_worktree("b");
    let original = repo.git_output(&["rev-parse", "b"]);
    let barriers = repo.home_path().join("barriers");
    std::fs::create_dir(&barriers).unwrap();
    let worker = repo.home_path().join("worker.py");
    std::fs::write(
        &worker,
        r#"import pathlib, sys, time
branch, role, directory = sys.argv[1], sys.argv[2], pathlib.Path(sys.argv[3])
def wait(name):
    deadline = time.monotonic() + 15
    while not (directory / name).exists():
        if time.monotonic() > deadline:
            raise RuntimeError(name)
        time.sleep(.01)
if role == 'delete':
    (directory / 'b-at-delete').touch()
    wait('release-b')
    sys.exit(7)
elif branch == 'a':
    wait('b-at-delete')
    print('a: important refusal', file=sys.stderr)
    sys.exit(3)
"#,
    )
    .unwrap();
    let worker = shell_escape::unix::escape(worker.to_string_lossy());
    let barriers_arg = shell_escape::unix::escape(barriers.to_string_lossy());
    repo.write_test_config(&format!(
        r#"pre-remove = """exec python3 {worker} {{{{ branch }}}} hook {barriers_arg}""""#
    ));
    let wrapper = repo.home_path().join("git-wrapper");
    std::fs::create_dir(&wrapper).unwrap();
    write_prune_git_wrapper(
        &wrapper,
        &which::which("git").unwrap(),
        &format!("if has_delete b; then exec python3 {worker} b delete {barriers_arg}; fi"),
    );
    let mut cmd = repo.wt_command();
    crate::common::prepend_path(&mut cmd, &wrapper);
    cmd.args(["-vv", "step", "prune", "--yes", "--min-age=0s"])
        .env("RAYON_NUM_THREADS", "2")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let job = crate::common::SignalJob::spawn_command(&repo, cmd, barriers.join("release-b"));
    let trace = repo.root_path().join(".git/wt/logs/trace.jsonl");
    crate::common::wait_for("ordinary failure before captured Git error", || {
        std::fs::read_to_string(&trace).is_ok_and(|records| {
            parse_lines(&records).into_iter().any(|entry| {
                matches!(entry.kind, TraceEntryKind::Span { name, .. } if name == "prune-remove:a")
            })
        })
    });
    assert!(barriers.join("b-at-delete").exists());
    std::fs::write(barriers.join("release-b"), "").unwrap();
    let output = job.output();
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(stderr.contains("a: important refusal"), "{stderr}");
    assert!(stderr.contains("failed (exit code 3)"), "{stderr}");
    assert!(
        stderr.contains("To skip pre-remove hooks, re-run with --no-hooks"),
        "{stderr}"
    );
    assert!(failed.exists());
    assert_eq!(repo.git_output(&["rev-parse", "b"]), original);
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq)]
enum SerializedDeleteFailure {
    None,
    Moved,
    Locked,
    ClassificationError,
}

/// All worktrees stage and clean up while the first CAS is blocked. Waiting
/// deletions never overlap, and one candidate's failure does not strand
/// already-waiting peers.
#[cfg(unix)]
#[rstest]
#[case::deleted(SerializedDeleteFailure::None)]
#[case::moved(SerializedDeleteFailure::Moved)]
#[case::locked(SerializedDeleteFailure::Locked)]
#[case::classification_error(SerializedDeleteFailure::ClassificationError)]
fn test_prune_serializes_safe_deletions(
    mut repo: TestRepo,
    #[case] failure: SerializedDeleteFailure,
) {
    use path_slash::PathExt as _;
    use std::io::{BufRead as _, BufReader};
    use std::process::Stdio;

    repo.commit("initial");
    let names: Vec<_> = (0..8).map(|i| format!("serialized-{i}")).collect();
    let worktrees: Vec<_> = names.iter().map(|name| repo.add_worktree(name)).collect();
    let original_sha = repo.git_output(&["rev-parse", "main"]);
    let advanced_sha =
        repo.git_output(&["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "advanced"]);
    assert_ne!(advanced_sha, original_sha);
    repo.run_git(&["pack-refs", "--all", "--prune"]);
    repo.run_git(&["config", "core.packedRefsTimeout", "0"]);
    let common = crate::common::resolve_git_common_dir(repo.root_path());
    let barriers = repo.home_path().join("barriers");
    std::fs::create_dir_all(&barriers).unwrap();
    let hooks = repo.home_path().join("post-hooks");
    repo.write_test_config(&format!(
        "post-remove = 'echo {{ branch }} >> {}'",
        hooks.to_slash_lossy()
    ));
    let wrapper = repo.home_path().join("git-wrapper");
    std::fs::create_dir_all(&wrapper).unwrap();
    let real_git = which::which("git").unwrap();
    let real = shell_escape::unix::escape(real_git.to_string_lossy());
    write_prune_git_wrapper(
        &wrapper,
        &real_git,
        &format!(
            r#"
if [ "$1 $2 $3 $4" = 'show-ref --verify --hash --' ] &&
   [ -f "$WORKTRUNK_TEST_CAS_BARRIERS/locked-ref" ] &&
   [ "$5" = "$(cat "$WORKTRUNK_TEST_CAS_BARRIERS/locked-ref")" ]; then
  if [ "$WORKTRUNK_TEST_CAS_FAILURE" = classification-error ]; then
    touch "$WORKTRUNK_TEST_CAS_BARRIERS/classification-error"
    printf 'classification unavailable\n' >&2
    exit 128
  fi
fi
if [ "$1 $2" = 'update-ref -d' ] &&
   mkdir "$WORKTRUNK_TEST_CAS_BARRIERS/first" 2>/dev/null; then
  printf '%s\n' "$4" > "$WORKTRUNK_TEST_CAS_BARRIERS/first-ref"
  i=0
  while [ ! -f "$WORKTRUNK_TEST_CAS_BARRIERS/release" ]; do
    i=$((i+1))
    if [ "$i" -gt 600 ]; then
      touch "$WORKTRUNK_TEST_CAS_BARRIERS/timeout"
      exit 2
    fi
    sleep 0.05
  done
  case "$WORKTRUNK_TEST_CAS_FAILURE" in
    moved)
      {real} update-ref "$4" "$WORKTRUNK_TEST_CAS_ADVANCE" || exit 2
      ;;
    locked|classification-error)
      printf '%s\n' "$4" > "$WORKTRUNK_TEST_CAS_BARRIERS/locked-ref"
      lock="$WORKTRUNK_TEST_CAS_COMMON/$4.lock"
      mkdir -p "${{lock%/*}}"
      printf 'external writer\n' > "$lock"
      ;;
  esac
fi
"#
        ),
    );
    let mode = match failure {
        SerializedDeleteFailure::None => "",
        SerializedDeleteFailure::Moved => "moved",
        SerializedDeleteFailure::Locked => "locked",
        SerializedDeleteFailure::ClassificationError => "classification-error",
    };
    let mut cmd = repo.wt_command();
    crate::common::prepend_path(&mut cmd, &wrapper);
    let mut child = cmd
        .env("RAYON_NUM_THREADS", "8")
        .env("RUST_LOG", "worktrunk::git::ref_deletion=debug")
        .env("WORKTRUNK_TEST_CAS_BARRIERS", &barriers)
        .env("WORKTRUNK_TEST_CAS_COMMON", &common)
        .env("WORKTRUNK_TEST_CAS_FAILURE", mode)
        .env("WORKTRUNK_TEST_CAS_ADVANCE", advanced_sha.trim())
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let child_stderr = child.stderr.take().unwrap();
    let release = barriers.join("release");
    let cleanup_marker = barriers.join("cleanup-before-cas");
    let first_ref_marker = barriers.join("first-ref");
    let trash = common.join("wt/trash");
    let recorded_calls = wrapper.clone();
    let reader = std::thread::spawn(move || {
        let mut waiting = 0;
        let mut captured = Vec::new();
        for line in BufReader::new(child_stderr).split(b'\n') {
            let line = line.unwrap();
            let text = String::from_utf8_lossy(&line).ansi_strip().into_owned();
            if text.contains("Waiting for safe branch deletion") {
                waiting += 1;
                if waiting == 8 {
                    assert!(worktrees.iter().all(|path| !path.exists()));
                    crate::common::wait_for("first CAS blocked", || first_ref_marker.exists());
                    crate::common::wait_for("trash cleanup while CAS is blocked", || {
                        std::fs::read_dir(&trash).unwrap().next().is_none()
                    });
                    // All peers reached the coordinator; an unlocked deletion
                    // could now start. Keep observing for the absence window.
                    let started = std::time::Instant::now();
                    while started.elapsed() < worktrunk::testing::SLEEP_FOR_ABSENCE_CHECK {
                        assert_eq!(prune_delete_calls(&recorded_calls).len(), 1);
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    std::fs::write(&cleanup_marker, "cleaned").unwrap();
                    std::fs::write(&release, "ready").unwrap();
                }
            }
            captured.extend(line);
            captured.push(b'\n');
        }
        captured
    });
    let output = child.wait_with_output().unwrap();
    let stderr_bytes = reader.join().unwrap();
    let stderr = String::from_utf8_lossy(&stderr_bytes)
        .ansi_strip()
        .into_owned();
    assert!(
        !barriers.join("timeout").exists(),
        "waiting deletions did not all arrive:\n{stderr}"
    );
    assert!(barriers.join("cleanup-before-cas").exists());
    assert_eq!(
        output.status.success(),
        matches!(
            failure,
            SerializedDeleteFailure::None | SerializedDeleteFailure::Moved
        ),
        "{stderr}"
    );
    let calls = prune_delete_calls(&wrapper);
    assert_eq!(calls.len(), 8, "{stderr}");
    let first_ref = std::fs::read_to_string(barriers.join("first-ref")).unwrap();
    let mut attempted = std::collections::HashSet::new();
    for call in calls {
        let mut args = call.lines();
        let reference = args.next().unwrap();
        assert!(
            attempted.insert(reference.to_owned()),
            "no blind CAS retries"
        );
        assert_eq!(args.next().unwrap(), original_sha.trim());
        assert!(args.next().is_none());
    }
    for name in &names {
        let reference = format!("refs/heads/{name}");
        let result = repo
            .git_command()
            .args(["rev-parse", "--verify", &reference])
            .run()
            .unwrap();
        let retained = failure != SerializedDeleteFailure::None && reference == first_ref.trim();
        assert_eq!(result.status.success(), retained, "{name}: {stderr}");
        if retained {
            assert_eq!(
                String::from_utf8_lossy(&result.stdout).trim(),
                if failure == SerializedDeleteFailure::Moved && reference == first_ref.trim() {
                    advanced_sha.trim()
                } else {
                    original_sha.trim()
                }
            );
        }
    }
    if failure == SerializedDeleteFailure::Moved {
        assert!(stderr.contains("moved during deletion"), "{stderr}");
    } else if failure != SerializedDeleteFailure::None {
        assert!(stderr.contains(".lock"), "{stderr}");
        assert!(!stderr.contains("moved during deletion"), "{stderr}");
        assert!(common.join(format!("{}.lock", first_ref.trim())).is_file());
    }
    if failure == SerializedDeleteFailure::ClassificationError {
        assert!(barriers.join(mode).exists());
        assert!(
            !stderr.contains("classification unavailable"),
            "classification failure must preserve original mutation error: {stderr}"
        );
    }
    crate::common::wait_for("all staged removals run post-remove", || {
        std::fs::read_to_string(&hooks).is_ok_and(|text| text.lines().count() == 8)
    });
}

/// Current-directory trash cleanup runs before CAS; the empty replacement
/// directory remains usable until the branch result lets prune finish.
#[cfg(unix)]
#[rstest]
fn test_prune_current_placeholder_survives_blocked_cas(mut repo: TestRepo) {
    repo.commit("initial");
    let original = repo.add_worktree("blocked-current");
    let barriers = repo.home_path().join("barriers");
    std::fs::create_dir_all(&barriers).unwrap();
    let wrapper = repo.home_path().join("git-wrapper");
    std::fs::create_dir_all(&wrapper).unwrap();
    write_prune_git_wrapper(
        &wrapper,
        &which::which("git").unwrap(),
        r#"
if has_delete blocked-current; then
  touch "$WORKTRUNK_TEST_CURRENT_BARRIERS/started"
  i=0
  while [ ! -f "$WORKTRUNK_TEST_CURRENT_BARRIERS/release" ]; do
    i=$((i+1))
    if [ "$i" -gt 600 ]; then
      touch "$WORKTRUNK_TEST_CURRENT_BARRIERS/timeout"
      exit 2
    fi
    sleep 0.05
  done
fi
"#,
    );
    let mut cmd = repo.wt_command();
    crate::common::prepend_path(&mut cmd, &wrapper);
    let child = cmd
        .current_dir(&original)
        .env("WORKTRUNK_TEST_CURRENT_BARRIERS", &barriers)
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    crate::common::wait_for("current-worktree CAS started", || {
        barriers.join("started").exists()
    });
    let trash = crate::common::resolve_git_common_dir(repo.root_path()).join("wt/trash");
    crate::common::wait_for("current-worktree trash cleaned while CAS waits", || {
        std::fs::read_dir(&trash).unwrap().next().is_none()
    });
    assert!(
        original.is_dir(),
        "current-directory placeholder must remain while CAS waits"
    );
    assert!(original.read_dir().unwrap().next().is_none());
    // The placeholder cleaner has a one-second delay. Keep CAS blocked past
    // that delay so prematurely scheduling it cannot pass on a fast machine.
    let absence_window =
        std::time::Duration::from_secs(1) + worktrunk::testing::SLEEP_FOR_ABSENCE_CHECK;
    let started = std::time::Instant::now();
    while started.elapsed() < absence_window {
        assert!(
            original.is_dir(),
            "placeholder removed before CAS completed"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    std::fs::write(barriers.join("release"), "ready").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!barriers.join("timeout").exists());
    crate::common::wait_for("current-directory placeholder removed after CAS", || {
        !original.exists()
    });
    assert!(
        !repo
            .git_command()
            .args(["rev-parse", "--verify", "refs/heads/blocked-current"])
            .run()
            .unwrap()
            .status
            .success()
    );
}

/// A failing removal leaves the rest of the queue to go on.
///
/// Integrated orphan branches scan in sorted order with a single worker
/// (`RAYON_NUM_THREADS=1`), so the jobs run FIFO. A `git` shim makes
/// `abort-a`'s CAS delete fail *after* deleting the ref (so
/// `cas_delete_branch_outcome`'s re-check finds it gone and propagates the
/// error rather than reporting `RetainedRaced`). The branches queued behind it
/// are still deleted, and prune names the one it couldn't confirm and exits
/// non-zero. Unix-only for the same `CreateProcess` shim reason as the canary
/// above.
#[cfg(unix)]
#[rstest]
fn test_prune_goes_on_past_a_failed_removal(repo: TestRepo) {
    repo.commit("initial");

    repo.create_branch("abort-0");
    repo.create_branch("abort-a");
    repo.create_branch("abort-b");
    repo.create_branch("abort-c");

    let mut cmd = repo.wt_command();
    cmd.env("RAYON_NUM_THREADS", "1"); // FIFO: abort-0 completes before abort-a fails
    let git_wrapper_dir = repo.home_path().join("git-wrapper");
    std::fs::create_dir_all(&git_wrapper_dir).unwrap();
    write_failing_branch_delete_wrapper(&git_wrapper_dir, &which::which("git").unwrap());
    crate::common::prepend_path(&mut cmd, &git_wrapper_dir);
    cmd.env("WT_TEST_FAIL_DELETE_BRANCH", "abort-a");

    let output = cmd
        .args(["step", "prune", "--yes", "--min-age=0s", "--format=json"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !output.status.success(),
        "a failed removal must fail the run:\n{stderr}"
    );
    assert!(
        stderr
            .ansi_strip()
            .contains("Failed to delete branch abort-a"),
        "the error should carry the failing candidate's context:\n{stderr}"
    );
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let completed: Vec<_> = response
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["branch"].as_str().unwrap())
        .collect();
    assert_eq!(completed, ["abort-0", "abort-b", "abort-c"], "{response}");
    let branches = repo.git_output(&["branch", "--format=%(refname:short)"]);
    assert!(!branches.contains("abort-"), "{branches}");
}

/// Ctrl-C while the first of three hooks runs. Prune starts nothing more, and
/// names every worktree it left, the current one included.
#[cfg(unix)]
#[rstest]
fn test_prune_interrupt_names_what_was_left(
    mut repo: TestRepo,
    #[values(false, true)] current: bool,
) {
    use std::os::unix::process::ExitStatusExt;

    repo.commit("initial");
    for branch in ["merged-a", "merged-b", "merged-c"] {
        repo.add_worktree(branch);
    }
    repo.write_test_config(
        r#"pre-remove = "if [ {{ branch }} = merged-a ]; then kill -INT $PPID; sleep 0.2; exit 1; fi""#,
    );

    let cwd = if current {
        &repo.worktrees["merged-c"]
    } else {
        repo.root_path()
    };
    let output = repo
        .wt_command()
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .current_dir(cwd)
        .env("RAYON_NUM_THREADS", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();

    assert_eq!(output.status.signal(), Some(nix::libc::SIGINT), "{stderr}");
    assert!(
        stderr.contains("Not removed: merged-a, merged-b, merged-c"),
        "{stderr}"
    );
    for branch in ["merged-a", "merged-b", "merged-c"] {
        assert!(repo.worktrees[branch].join(".git").exists(), "{stderr}");
    }
}

/// One worktree whose hook fails doesn't keep the others: prune removes them,
/// the current one included, then reports the failure and what it left.
#[rstest]
fn test_prune_failed_hook_leaves_only_its_worktree(mut repo: TestRepo) {
    repo.commit("initial");
    for branch in ["merged-a", "merged-b", "merged-c"] {
        repo.add_worktree(branch);
    }
    // Undefined in the detached worktree, so its hook can't expand.
    repo.detach_head_in_worktree("merged-b");
    repo.write_test_config(r#"pre-remove = "echo {{ branch }}""#);

    let mut cmd = make_snapshot_cmd(
        &repo,
        "step",
        &["prune", "--yes", "--min-age=0s"],
        Some(&repo.worktrees["merged-c"]),
    );
    cmd.env("RAYON_NUM_THREADS", "1"); // deterministic output order
    assert_cmd_snapshot!(cmd);

    assert!(!repo.worktrees["merged-a"].exists());
    assert!(repo.worktrees["merged-b"].join(".git").exists());
    assert!(!repo.worktrees["merged-c"].join(".git").exists());
}

/// A `post-remove` hook that can't run fails after its worktree is gone, and the
/// failure is reported under that worktree's name.
#[rstest]
fn test_prune_names_the_worktree_whose_post_remove_failed(mut repo: TestRepo) {
    repo.commit("initial");
    for branch in ["merged-a", "merged-b"] {
        repo.add_worktree(branch);
    }
    // Undefined in the detached worktree, so its hook can't expand.
    repo.detach_head_in_worktree("merged-a");
    repo.write_test_config(r#"post-remove = "echo {{ branch }}""#);

    let output = repo
        .wt_command()
        .args(["step", "prune", "--yes", "--min-age=0s"])
        .env("RAYON_NUM_THREADS", "1")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    let failure = stderr
        .split_once("▲ Failed after removing ")
        .unwrap_or_else(|| panic!("{stderr}"))
        .1;
    assert!(
        failure.lines().next().unwrap().ends_with("merged-a:"),
        "{stderr}"
    );
    assert!(failure.contains("undefined variable branch"), "{stderr}");
    assert!(!stderr.contains("Not removed"), "{stderr}");
}

/// Record the exact ref and expected SHA while letting shims intercept CAS.
#[cfg(unix)]
fn write_prune_git_wrapper(dir: &std::path::Path, real_git: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;

    let real_git = shell_escape::unix::escape(real_git.to_string_lossy());
    let shell_dir = shell_escape::unix::escape(dir.to_string_lossy());
    let script = format!(
        r#"#!/bin/sh
if [ "$1 $2" = 'update-ref -d' ]; then
  printf '%s\n%s\n' "$4" "$5" > {shell_dir}/delete-$$
fi
has_delete() {{
  [ "$original_command" = "update-ref -d --no-deref refs/heads/$1" ]
}}
run_git() {{
  {real_git} "$@"
}}
original_command="$1 $2 $3 $4"
{body}
run_git "$@"
"#
    );
    let path = dir.join("git");
    std::fs::write(&path, script).unwrap();
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).unwrap();
}

#[cfg(unix)]
fn prune_delete_calls(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("delete-")
        })
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect()
}

/// Advance or remove the requested ref before rejecting its CAS transaction.
#[cfg(unix)]
fn write_failing_branch_delete_wrapper(dir: &std::path::Path, real_git: &std::path::Path) {
    let real = shell_escape::unix::escape(real_git.to_string_lossy());
    write_prune_git_wrapper(
        dir,
        real_git,
        &format!(
            r#"
if has_delete "$WT_TEST_FAIL_DELETE_BRANCH"; then
  if [ -n "$WORKTRUNK_TEST_FAIL_DELETE_REPLACEMENT_SHA" ]; then
    {real} update-ref "refs/heads/$WT_TEST_FAIL_DELETE_BRANCH" "$WORKTRUNK_TEST_FAIL_DELETE_REPLACEMENT_SHA" || exit 2
  else
    {real} update-ref -d "refs/heads/$WT_TEST_FAIL_DELETE_BRANCH" || true
  fi
  exit 1
fi
"#
        ),
    );
}

/// Keep the later age read behind a completed packed-ref transaction.
#[cfg(unix)]
fn write_deletion_ordering_git_wrapper(dir: &std::path::Path, real_git: &std::path::Path) {
    write_prune_git_wrapper(
        dir,
        real_git,
        r#"
if has_delete packed-a; then
  run_git "$@"
  status=$?
  : > "$WT_TEST_BARRIER_DIR/deleted-packed-a"
  exit $status
fi
if [ "$1 $2" = "reflog show" ]; then
  case " $* " in
    *" refs/heads/packed-b "*)
      i=0
      while [ ! -e "$WT_TEST_BARRIER_DIR/deleted-packed-a" ]; do
        i=$((i+1))
        if [ "$i" -gt 300 ]; then
          : > "$WT_TEST_BARRIER_DIR/timeout"
          break
        fi
        sleep 0.05
      done
      if [ -n "$WORKTRUNK_TEST_FAIL_REFLOG_READ" ]; then
        echo 'reflog read failed' >&2
        exit 7
      fi
      ;;
  esac
fi
"#,
    );
}

/// Rendezvous before staging and expose concurrent packed-ref writers.
#[cfg(unix)]
fn write_barrier_git_wrapper(dir: &std::path::Path, real_git: &std::path::Path) {
    write_prune_git_wrapper(
        dir,
        real_git,
        r#"
if has_delete para-a || has_delete para-b; then
  if (set -C; : > "$WORKTRUNK_TEST_PACKED_REFS_LOCK") 2>/dev/null; then
    sleep "$WORKTRUNK_TEST_REF_LOCK_WINDOW"
    rm "$WORKTRUNK_TEST_PACKED_REFS_LOCK"
  else
    : > "$WT_TEST_BARRIER_DIR/contended"
  fi
fi
if [ "$1 $2" = "fsmonitor--daemon stop" ]; then
  case "$PWD" in
    *.para-a) own=para-a; other=para-b ;;
    *.para-b) own=para-b; other=para-a ;;
    *) run_git "$@"; exit $? ;;
  esac
  : > "$WT_TEST_BARRIER_DIR/started-$own"
  i=0
  while [ ! -e "$WT_TEST_BARRIER_DIR/started-$other" ]; do
    i=$((i+1))
    if [ "$i" -gt 300 ]; then
      : > "$WT_TEST_BARRIER_DIR/timeout-$own"
      break
    fi
    sleep 0.05
  done
fi
"#,
    );
}

#[cfg(unix)]
fn write_delaying_git_wrapper(dir: &std::path::Path, real_git: &std::path::Path) {
    write_prune_git_wrapper(
        dir,
        real_git,
        r#"
if has_delete "$WT_PRUNE_DELAY_BRANCH" || { [ "$1" = branch ] && [ "$2" = -D ] && [ "$4" = "$WT_PRUNE_DELAY_BRANCH" ]; }; then
  : > "$WT_PRUNE_BRANCH_DELETE_STARTED"
  sleep 2
fi
"#,
    );
}

/// `wt step prune` sweeps stale worktrees unattended, so it's the worst place to
/// delete a branch another worktree still has checked out — the user isn't
/// watching, and the survivor is left at a null OID with an unresolvable `HEAD`.
/// It shares `prepare_worktree_removal` with `wt remove`, and this pins that it
/// keeps sharing the guard.
#[rstest]
fn test_prune_retains_branch_checked_out_in_another_worktree(mut repo: TestRepo) {
    let survivor = repo.add_worktree("feature");

    // A `--force` duplicate whose directory then disappears out-of-band: prune
    // finds a stale entry whose branch is still live in `survivor`.
    let dup = repo.root_path().parent().unwrap().join("repo.feature-dup");
    repo.run_git(&[
        "worktree",
        "add",
        "--force",
        dup.to_str().unwrap(),
        "feature",
    ]);
    std::fs::remove_dir_all(&dup).unwrap();

    // Default `min-age`, deliberately: it holds `survivor` back as too young
    // while the stale entry is pruned regardless of age. That asymmetry is what
    // leaves a live checkout standing when the branch deletion runs — with
    // `--min-age=0s` prune would remove both worktrees, and the branch would be
    // free to delete by the time it did.
    let output = repo
        .wt_command()
        .args(["step", "prune", "--yes"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "prune should succeed:\n{stderr}");

    let branch_exists = repo
        .git_command()
        .args(["show-ref", "--verify", "--quiet", "refs/heads/feature"])
        .run()
        .unwrap()
        .status
        .success();
    assert!(
        branch_exists,
        "prune must retain a branch another worktree still has checked out:\n{stderr}",
    );

    assert!(
        repo.git_command()
            .args(["rev-parse", "--verify", "HEAD"])
            .current_dir(&survivor)
            .run()
            .unwrap()
            .status
            .success(),
        "survivor must resolve HEAD to a commit, not a deleted branch:\n{stderr}",
    );

    // All the run took is the stale worktree entry, so that is what the summary
    // counts. Counting the candidate's kind instead would announce a branch the
    // run deliberately kept, contradicting the retention line above it.
    assert!(
        stderr.contains("Pruned 1 worktree") && !stderr.contains("Pruned 1 branch"),
        "summary must count the pruned entry, not the retained branch:\n{stderr}",
    );
}

/// Exclusive removals own input: foreground cleanup serializes with the other
/// candidates, and the current worktree is deferred until the fan-out finishes.
#[rstest]
#[case::foreground(true)]
#[case::current_worktree(false)]
fn test_prune_exclusive_pre_remove_hooks_inherit_stdin(
    mut repo: TestRepo,
    #[case] foreground: bool,
) {
    use path_slash::PathExt as _;
    use std::io::Write;
    use std::process::Stdio;

    repo.commit("initial");
    let worktree = repo.add_worktree("exclusive");
    let input_marker = repo.home_path().join("hook-input.txt");
    repo.write_test_config(&format!(
        "pre-remove = 'cat > {}'",
        input_marker.to_slash_lossy()
    ));
    let mut command = repo.wt_command();
    command.args(["step", "prune", "--yes", "--min-age=0s"]);
    if foreground {
        command.arg("--foreground");
    } else {
        command.current_dir(&worktree);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"exclusive hook input\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(input_marker).unwrap(),
        "exclusive hook input\n"
    );
    crate::common::assert_worktree_removed(&worktree);
}

/// `--no-delete-branch` keeps every branch: an integrated worktree is removed
/// with its branch retained, a stale entry is pruned with its branch retained,
/// and an integrated branch with no worktree is no candidate at all, since
/// deleting it is its only action.
#[rstest]
fn test_prune_no_delete_branch_keeps_branches(mut repo: TestRepo) {
    repo.commit("initial");
    let live = repo.add_worktree("merged-live");
    let stale = repo.add_worktree("merged-stale");
    std::fs::remove_dir_all(&stale).unwrap();
    repo.create_branch("orphan");

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--no-delete-branch",
            "--yes",
            "--min-age=0s",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("Pruned 2 worktrees\n"),
        "summary should count only the 2 pruned worktrees (not retained branches):\n{stderr}"
    );

    assert!(!live.exists(), "the integrated worktree should be removed");
    for branch in ["merged-live", "merged-stale", "orphan"] {
        repo.run_git(&["rev-parse", "--verify", &format!("refs/heads/{branch}")]);
    }
    let worktrees = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(
        !worktrees.contains("merged-stale"),
        "the stale entry should be pruned; got:\n{worktrees}"
    );
}

/// `[remove] delete-branch = false` applies to prune as it does to
/// `wt remove`: the dry run reports no branch deletion and drops the orphan,
/// and `--delete-branch` restores deletion for one run.
#[rstest]
fn test_prune_respects_remove_delete_branch_config(mut repo: TestRepo) {
    repo.commit("initial");
    repo.write_test_config(
        r#"[remove]
delete-branch = false
"#,
    );
    repo.add_worktree("merged");
    repo.create_branch("orphan");

    let dry_run = |extra: &[&str]| -> serde_json::Value {
        let output = repo
            .wt_command()
            .args([
                "step",
                "prune",
                "--dry-run",
                "--format=json",
                "--min-age=0s",
            ])
            .args(extra)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };

    let kept = dry_run(&[]);
    let kept = kept.as_array().unwrap();
    assert_eq!(kept.len(), 1, "only the worktree is a candidate: {kept:?}");
    assert_eq!(kept[0]["branch"], "merged");
    assert_eq!(kept[0]["branch_deleted"], false);

    let deleted = dry_run(&["--delete-branch"]);
    let deleted = deleted.as_array().unwrap();
    assert_eq!(deleted.len(), 2, "worktree and orphan: {deleted:?}");
    assert!(
        deleted.iter().all(|c| c["branch_deleted"] == true),
        "{deleted:?}"
    );
}

/// `--no-hooks` runs no project hooks and skips loading `.config/wt.toml`, so
/// an unapproved `pre-remove` neither runs nor holds the candidate back, and
/// a malformed `.config/wt.toml` does not block pruning.
#[rstest]
fn test_prune_no_hooks_skips_unapproved_hooks(mut repo: TestRepo) {
    let (wt_path, marker) = prune_pre_remove_setup(&mut repo);

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--foreground",
            "--no-hooks",
            "--min-age=0s",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("approval required"), "{stderr}");
    assert!(!wt_path.exists(), "the merged worktree should be removed");
    assert!(!marker.exists(), "the pre-remove hook must not run");

    let malformed_wt = repo.add_worktree("merged-malformed");
    repo.write_project_config("invalid = [toml");

    let failed = repo
        .wt_command()
        .args(["step", "prune", "--foreground", "--min-age=0s"])
        .output()
        .unwrap();
    assert!(
        !failed.status.success(),
        "enabled hooks should fail on malformed .config/wt.toml; stderr:\n{}",
        String::from_utf8_lossy(&failed.stderr)
    );
    assert!(
        malformed_wt.exists(),
        "failed prune should leave the worktree in place"
    );

    let output = repo
        .wt_command()
        .args([
            "step",
            "prune",
            "--foreground",
            "--no-hooks",
            "--min-age=0s",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        !malformed_wt.exists(),
        "the merged worktree should be removed even with malformed .config/wt.toml"
    );
}

/// `--reap` scans each removed worktree for processes before removing it.
#[cfg(unix)]
#[rstest]
fn test_prune_reap_no_processes(mut repo: TestRepo) {
    repo.commit("initial");
    let wt_path = repo.add_worktree("merged-reap");

    let output = repo
        .wt_command()
        .args(["step", "prune", "--reap", "--yes", "--min-age=0s"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr
            .ansi_strip()
            .contains("No processes to reap under merged-reap worktree"),
        "{stderr}"
    );
    assert!(!wt_path.exists());
}

/// A default branch renamed after `worktrunk.default-branch` cached the old
/// name: prune names the stale cache and how to reset it instead of git's
/// `Needed a single revision`. It says so once, however many candidates the
/// check fails for.
#[rstest]
fn test_prune_with_stale_default_branch_cache(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature");
    repo.add_worktree("other");
    repo.run_git(&["config", "worktrunk.default-branch", "main"]);
    repo.run_git(&["branch", "-m", "main", "next"]);

    for args in [
        &["prune", "--dry-run", "--min-age=0s"][..],
        &["prune", "--yes", "--min-age=0s"][..],
    ] {
        let output = make_snapshot_cmd(&repo, "step", args, None)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr)
            .ansi_strip()
            .into_owned();
        assert!(!output.status.success(), "{stderr}");
        assert!(
            stderr
                .matches("Default branch main does not exist locally")
                .count()
                == 1
                && stderr.contains("wt config state default-branch clear")
                && !stderr.contains("Needed a single revision"),
            "{stderr}"
        );
    }
    assert!(worktree_path.exists());
}
