//! Integration tests for `wt step relocate`

use crate::common::{TestRepo, configure_directive_file, directive_file, make_snapshot_cmd, repo};
use insta_cmd::assert_cmd_snapshot;
use path_slash::PathExt as _;
use rstest::rstest;
use std::fs;
use std::path::Path;

/// Get the parent directory of the repo (where worktrees are created)
fn worktree_parent(repo: &TestRepo) -> std::path::PathBuf {
    repo.root_path().parent().unwrap().to_path_buf()
}

/// Assert that the worktree at `path` has `branch` checked out.
fn assert_branch_at(repo: &TestRepo, path: &Path, branch: &str) {
    let output = repo
        .git_command()
        .current_dir(path)
        .args(["branch", "--show-current"])
        .run()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        branch,
        "{} should contain {branch}",
        path.display()
    );
}

/// Assert that relocate left nothing in its staging directory. The executor
/// removes the directory once it is empty, so any leftover entry keeps it.
fn assert_staging_empty(repo: &TestRepo) {
    let staging = repo.root_path().join(".git/wt/staging/relocate");
    assert!(
        !staging.exists(),
        "nothing should be stranded in {}: {:?}",
        staging.display(),
        fs::read_dir(&staging).map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
    );
}

/// Test with no mismatched worktrees
#[rstest]
fn test_relocate_no_mismatches(mut repo: TestRepo) {
    // Create a worktree at the expected location
    repo.add_worktree("feature");

    // All worktrees should be at expected paths
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "step", &["relocate"], None));
}

/// Test relocating a single mismatched worktree
#[rstest]
fn test_relocate_single_mismatch(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create a worktree manually at a non-standard location
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    // Relocate should move it to the expected path
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "step", &["relocate"], None));

    // Verify the worktree was moved to expected location
    let expected_path = parent.join("repo.feature");
    assert!(
        expected_path.exists(),
        "Worktree should be at expected path: {}",
        expected_path.display()
    );
    assert!(
        !wrong_path.exists(),
        "Old worktree path should no longer exist: {}",
        wrong_path.display()
    );
}

/// Test dry run shows what would be moved
#[rstest]
fn test_relocate_dry_run(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create a worktree at a non-standard location
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    // Dry run should show what would be moved without actually moving
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "--dry-run"],
        None
    ));

    // Verify the worktree was NOT moved
    assert!(
        wrong_path.exists(),
        "Worktree should still be at wrong path in dry run: {}",
        wrong_path.display()
    );
}

/// `--dry-run` lists what the same command would move. It names the worktrees a
/// real run skips (locked, dirty main, conflicted under `--commit`, blocked
/// targets), and commits and backs up nothing under the flags that would.
#[rstest]
fn test_relocate_dry_run_reports_skips(repo: TestRepo) {
    let parent = worktree_parent(&repo);
    // Create the conflicted worktree first since `add_conflicted_worktree`
    // commits to `main`.
    let conflicted = parent.join("wrong-conflicted");
    add_conflicted_worktree(&repo, "conflicted", &conflicted);
    let conflicted_head = repo.head_sha_in(&conflicted);

    let add = |branch: &str| {
        let path = parent.join(format!("wrong-{branch}"));
        repo.run_git(&["worktree", "add", "-b", branch, path.to_str().unwrap()]);
        path
    };
    add("clean");
    let locked = add("locked");
    repo.run_git(&["worktree", "lock", locked.to_str().unwrap()]);
    let dirty = add("dirty");
    fs::write(dirty.join("untracked.txt"), "work").unwrap();
    let blocked = add("blocked");
    fs::write(blocked.join("untracked.txt"), "blocked work").unwrap();
    let blocker = parent.join("repo.blocked");
    fs::create_dir(&blocker).unwrap();
    fs::write(blocker.join("file.txt"), "in the way").unwrap();

    // Put main worktree on a feature branch with uncommitted work so `--dry-run`
    // skips it without `--commit` and plans it with `--commit`.
    repo.run_git(&["checkout", "-b", "main-feature"]);
    fs::write(repo.root_path().join("main-dirty.txt"), "wip").unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "--dry-run"],
        None
    ), @"
    success: true
    exit_code: 0
    ----- stdout -----
    [2m○[22m 3 worktrees would be relocated:
    [107m [0m [1mclean[22m: _PARENT_/wrong-clean → _REPO_.clean
    [107m [0m [1mconflicted[22m: _PARENT_/wrong-conflicted → _REPO_.conflicted
    [107m [0m [1mdirty[22m: _PARENT_/wrong-dirty → _REPO_.dirty

    ----- stderr -----
    [33m▲[39m [33mSkipping [1mmain-feature[22m (uncommitted changes in main worktree)[39m
    [2m↳[22m [2mTo auto-commit changes before relocating, use [4m--commit[24m[22m
    [33m▲[39m [33mSkipping [1mlocked[22m (locked)[39m
    [33m▲[39m [33mSkipping [1mblocked[22m (path already exists @ _REPO_.blocked)[39m
    [2m↳[22m [2mTo back up blocking paths before relocating, use [4m--clobber[24m[22m
    ");
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "--dry-run", "--commit", "--clobber"],
        None
    ), @"
    success: true
    exit_code: 0
    ----- stdout -----
    [2m○[22m 4 worktrees would be relocated:
    [107m [0m [1mmain-feature[22m: _REPO_ → _REPO_.main-feature
    [107m [0m [1mblocked[22m: _PARENT_/wrong-blocked → _REPO_.blocked
    [107m [0m [1mclean[22m: _PARENT_/wrong-clean → _REPO_.clean
    [107m [0m [1mdirty[22m: _PARENT_/wrong-dirty → _REPO_.dirty

    ----- stderr -----
    [33m▲[39m [33mSkipping [1mconflicted[22m (1 path with unresolved conflicts)[39m
    [107m [0m conflict.txt
    [33m▲[39m [33mSkipping [1mlocked[22m (locked)[39m
    ");
    let output = repo
        .wt_command()
        .args(["step", "relocate", "--dry-run", "--commit", "--format=json"])
        .args(["blocked", "clean", "conflicted"])
        .output()
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(parsed["dry_run"], true);
    assert_eq!(parsed["entries"].as_array().unwrap().len(), 1, "{parsed}");
    assert_eq!(parsed["entries"][0]["branch"], "clean");
    assert_eq!(
        parsed["skipped"],
        serde_json::json!([
            {"branch": "conflicted", "reason": "unmerged"},
            {"branch": "blocked", "reason": "target_blocked"}
        ])
    );
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "--dry-run", "blocked"],
        None
    ), @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    [33m▲[39m [33mSkipping [1mblocked[22m (path already exists @ _REPO_.blocked)[39m
    [2m↳[22m [2mTo back up blocking paths before relocating, use [4m--clobber[24m[22m

    [2m○[22m Skipped 1 worktree
    ");

    assert!(dirty.join("untracked.txt").exists());
    assert_eq!(
        repo.git_output(&["rev-parse", "dirty"]),
        repo.git_output(&["rev-parse", "main"]),
        "a dry run commits nothing"
    );
    assert_eq!(
        repo.git_output(&["rev-parse", "main-feature"]),
        repo.git_output(&["rev-parse", "main"]),
        "a dry run commits nothing in main worktree"
    );
    assert_eq!(
        fs::read_to_string(blocker.join("file.txt")).unwrap(),
        "in the way"
    );
    assert!(parent.join("wrong-clean").exists());
    assert_eq!(repo.head_sha_in(&conflicted), conflicted_head);

    // Even in a real run, `--commit` must not commit a worktree whose target is
    // blocked and therefore skipped.
    let output = repo
        .wt_command()
        .args(["step", "relocate", "--commit", "blocked"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        repo.git_output(&["rev-parse", "blocked"]),
        repo.git_output(&["rev-parse", "main"]),
        "blocked worktree must not be committed when skipped"
    );
    assert!(blocked.join("untracked.txt").exists());
}

/// Test that locked worktrees are skipped
#[rstest]
fn test_relocate_locked_worktree(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create a worktree at a non-standard location and lock it
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);
    repo.run_git(&["worktree", "lock", wrong_path.to_str().unwrap()]);

    // Relocate should skip locked worktree
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "step", &["relocate"], None));

    // Verify the worktree was NOT moved
    assert!(
        wrong_path.exists(),
        "Locked worktree should not be moved: {}",
        wrong_path.display()
    );
}

/// Git refuses to move a worktree with a populated submodule. Trying anyway
/// left the other half of a swap in staging, and stopped every later move.
#[rstest]
fn test_relocate_skips_worktree_with_submodule(
    repo: TestRepo,
    #[values(false, true)] keeps_own_git_dir: bool,
) {
    let parent = worktree_parent(&repo);
    let source = parent.join("sub-source");
    fs::create_dir(&source).unwrap();
    repo.run_git_in(&source, &["init", "-b", "main"]);
    repo.run_git_in(&source, &["commit", "--allow-empty", "-m", "sub init"]);
    let allow_file = "protocol.file.allow=always";
    let source = source.to_str().unwrap();
    repo.run_git(&["-c", allow_file, "submodule", "add", source, "submod"]);
    repo.run_git(&["commit", "-m", "add submodule"]);

    // `alpha` and `beta` stand at each other's path; only `alpha` has its
    // submodule checked out.
    let alpha = parent.join("repo.beta");
    let beta = parent.join("repo.alpha");
    let gamma = parent.join("wrong-location");
    for (branch, path) in [("alpha", &alpha), ("beta", &beta), ("gamma", &gamma)] {
        repo.run_git(&["worktree", "add", "-b", branch, path.to_str().unwrap()]);
    }
    if keeps_own_git_dir {
        repo.run_git_in(&alpha, &["clone", source, "submod"]);
    } else {
        repo.run_git_in(&alpha, &["-c", allow_file, "submodule", "update", "--init"]);
    }

    assert_cmd_snapshot!(
        "relocate_skips_worktree_with_submodule",
        make_snapshot_cmd(&repo, "step", &["relocate"], None)
    );

    assert_eq!(
        repo.git_output(&["-C", alpha.to_str().unwrap(), "branch", "--show-current"]),
        "alpha"
    );
    assert_eq!(
        repo.git_output(&["-C", beta.to_str().unwrap(), "branch", "--show-current"]),
        "beta"
    );
    assert!(parent.join("repo.gamma").exists());
}

/// Test mixed success and skip (covers "Relocated X, skipped Y" output)
#[rstest]
fn test_relocate_mixed_success_and_skip(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create one worktree that can be moved
    let wrong_path1 = parent.join("wrong-location-1");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature1",
        wrong_path1.to_str().unwrap(),
    ]);

    // Create another worktree that is locked (will be skipped)
    let wrong_path2 = parent.join("wrong-location-2");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature2",
        wrong_path2.to_str().unwrap(),
    ]);
    repo.run_git(&["worktree", "lock", wrong_path2.to_str().unwrap()]);

    // Relocate should move feature1 and skip feature2
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "step", &["relocate"], None));

    // Verify feature1 was moved
    let expected_path1 = parent.join("repo.feature1");
    assert!(
        expected_path1.exists(),
        "feature1 should be at expected path: {}",
        expected_path1.display()
    );

    // Verify feature2 was NOT moved (locked)
    assert!(
        wrong_path2.exists(),
        "Locked feature2 should not be moved: {}",
        wrong_path2.display()
    );
}

/// Test that existing target path causes skip
#[rstest]
fn test_relocate_target_exists(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create a worktree at a non-standard location
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    // Create a directory at the expected location
    let expected_path = parent.join("repo.feature");
    fs::create_dir_all(&expected_path).unwrap();
    fs::write(expected_path.join("existing-file.txt"), "existing").unwrap();

    // Relocate should skip because target exists
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "step", &["relocate"], None));

    // Verify the worktree was NOT moved
    assert!(
        wrong_path.exists(),
        "Worktree should not be moved when target exists: {}",
        wrong_path.display()
    );
}

/// Test that dirty linked worktrees relocate cleanly without --commit.
///
/// `git worktree move` carries modified-tracked and untracked files along
/// with the worktree, so there's no reason to require a clean state. Issue
/// #3103.
#[rstest]
fn test_relocate_dirty_without_commit(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create a worktree at a non-standard location
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    // Make uncommitted changes - both modified and untracked
    fs::write(wrong_path.join("dirty.txt"), "untracked file").unwrap();
    // Modify a tracked file too (initial test commit creates README.md or similar).
    let tracked = wrong_path.join("modified-tracked.txt");
    fs::write(&tracked, "first").unwrap();
    repo.git_command()
        .args([
            "-C",
            wrong_path.to_str().unwrap(),
            "add",
            "modified-tracked.txt",
        ])
        .run()
        .unwrap();
    repo.git_command()
        .args([
            "-C",
            wrong_path.to_str().unwrap(),
            "commit",
            "-m",
            "add tracked",
        ])
        .run()
        .unwrap();
    fs::write(&tracked, "second").unwrap();

    // Relocate should move the dirty worktree
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "step", &["relocate"], None));

    // Verify the worktree was moved to its expected location, carrying both
    // the untracked and modified-tracked files with it.
    let expected_path = parent.join("repo.feature");
    assert!(
        expected_path.exists(),
        "Dirty worktree should be moved: {}",
        expected_path.display()
    );
    assert!(
        !wrong_path.exists(),
        "Old worktree path should no longer exist: {}",
        wrong_path.display()
    );
    assert!(
        expected_path.join("dirty.txt").exists(),
        "Untracked file should travel with the worktree",
    );
    assert_eq!(
        fs::read_to_string(expected_path.join("modified-tracked.txt")).unwrap(),
        "second",
        "Modified tracked file content should travel with the worktree",
    );
}

/// Test that a dirty main worktree is still skipped — its relocation runs
/// `git switch <default-branch>` which refuses to switch over uncommitted
/// changes.
#[rstest]
fn test_relocate_dirty_main_worktree_skipped(repo: TestRepo) {
    let parent = worktree_parent(&repo);
    let repo_path = repo.root_path().to_path_buf();

    // Switch main worktree to a feature branch so it becomes a relocation
    // candidate (expected path = repo.feature, not repo).
    repo.run_git(&["checkout", "-b", "feature"]);

    // Make uncommitted changes in main worktree
    fs::write(repo_path.join("dirty.txt"), "uncommitted").unwrap();

    // Relocate should skip the dirty main worktree
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "step", &["relocate"], None));

    // Main worktree stays put
    let expected_path = parent.join("repo.feature");
    assert!(
        !expected_path.exists(),
        "Dirty main worktree should not be relocated: {}",
        expected_path.display()
    );
}

/// Test that --commit auto-commits dirty worktrees before relocating
#[rstest]
fn test_relocate_dirty_with_commit(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create a worktree at a non-standard location
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    // Make uncommitted changes
    fs::write(wrong_path.join("dirty.txt"), "uncommitted changes").unwrap();

    // Configure mock LLM command via config file. It saves the prompt so the
    // assertion below can check which worktree the diff came from: `relocate`
    // commits worktrees other than the invoking one, and reading the diff from
    // the cwd (clean here) would describe nothing.
    let captured = repo.home_path().join("captured-prompt.txt");
    let worktrunk_config = format!(
        r#"
[commit.generation]
command = "cat > {} && echo 'chore: auto-commit before relocate'"
"#,
        captured.to_slash_lossy()
    );
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    // Relocate with --commit should commit then move
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "--commit"],
        None
    ));

    // Verify the worktree was moved to expected location
    let expected_path = parent.join("repo.feature");
    assert!(
        expected_path.exists(),
        "Worktree should be at expected path after commit: {}",
        expected_path.display()
    );
    assert!(
        !wrong_path.exists(),
        "Old worktree path should no longer exist: {}",
        wrong_path.display()
    );

    // The generator described the committed worktree, not the invoking one.
    let prompt = fs::read_to_string(&captured).expect("generator received no prompt");
    assert!(
        prompt.contains("dirty.txt") && prompt.contains("+uncommitted changes"),
        "the prompt must carry the committed worktree's diff; got:\n{prompt}"
    );
}

/// A clobber backup can fail after validation has already committed work.
/// Keep that commit and validation skips visible even though no worktree moved.
#[cfg(unix)]
#[rstest]
#[case::json(true)]
#[case::text(false)]
fn test_relocate_json_retains_commits_when_clobber_backup_fails(
    repo: TestRepo,
    #[case] json: bool,
) {
    let parent = worktree_parent(&repo);
    let feature = parent.join("wrong-feature");
    let locked = parent.join("wrong-locked");
    for (branch, path) in [("feature", &feature), ("locked", &locked)] {
        repo.run_git(&["worktree", "add", "-b", branch, path.to_str().unwrap()]);
    }
    repo.run_git(&[
        "worktree",
        "lock",
        "--reason",
        "in use",
        locked.to_str().unwrap(),
    ]);
    fs::write(feature.join("dirty.txt"), "work to retain").unwrap();
    let before = repo.git_output(&["rev-parse", "feature"]);

    // The destination itself is valid on Unix filesystems, but appending the
    // timestamped backup suffix exceeds the 255-byte filename limit. This
    // exercises a real rename failure without depending on permissions/root.
    let destination_name = "x".repeat(250);
    let destination = parent.join(&destination_name);
    fs::write(&destination, "existing blocker").unwrap();
    fs::write(
        repo.test_config_path(),
        format!(
            r#"
worktree-path = "../{{% if branch == 'feature' %}}{destination_name}{{% else %}}repo.{{{{ branch }}}}{{% endif %}}"
[commit.generation]
command = "cat >/dev/null && echo 'commit before failed relocation'"
"#
        ),
    )
    .unwrap();
    let mut command = repo.wt_command();
    command.args([
        "step",
        "relocate",
        "feature",
        "locked",
        "--commit",
        "--clobber",
    ]);
    if json {
        command.arg("--format=json");
    }
    let output = command.output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Failed to move"), "{stderr}");
    assert!(stderr.contains("locked: in use"), "{stderr}");
    let after = repo.git_output(&["rev-parse", "feature"]);
    assert_ne!(
        after, before,
        "execution must have committed the dirty work before backup failed"
    );
    if json {
        let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let commits = response["commits"].as_array().unwrap();
        assert_eq!(commits.len(), 1, "{response}");
        assert_eq!(commits[0]["branch"], "feature");
        assert_eq!(commits[0]["commit"], after);
        assert_eq!(
            response["skipped"],
            serde_json::json!([{"branch": "locked", "reason": "locked"}])
        );
        assert!(response["entries"].as_array().unwrap().is_empty());
    } else {
        assert!(output.stdout.is_empty(), "{output:?}");
    }
    assert_eq!(
        fs::read_to_string(&destination).unwrap(),
        "existing blocker"
    );
    assert!(feature.is_dir());
    assert!(locked.is_dir());
}

/// Auto-commits are durable even when committing a later worktree fails.
#[rstest]
fn test_relocate_json_retains_commits_before_commit_failure(repo: TestRepo) {
    let parent = worktree_parent(&repo);
    for branch in ["a", "b"] {
        let path = parent.join(format!("wrong-{branch}"));
        repo.run_git(&["worktree", "add", "-b", branch, path.to_str().unwrap()]);
        fs::write(path.join("dirty.txt"), "new work").unwrap();
    }
    let marker = repo.home_path().join("first-commit-generated");
    let marker = shell_escape::unix::escape(marker.to_slash_lossy());
    fs::write(
        repo.test_config_path(),
        format!(
            r#"
[commit.generation]
command = "if test -e {marker}; then exit 1; fi; touch {marker}; echo 'commit before relocation'"
"#
        ),
    )
    .unwrap();
    let output = repo
        .wt_command()
        .args(["step", "relocate", "--commit", "--format=json"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let commits = response["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 1, "{response}");
    assert_eq!(commits[0]["branch"], "a");
    assert_eq!(commits[0]["stage_mode"], "all");
    assert_eq!(commits[0]["commit"], repo.git_output(&["rev-parse", "a"]));
    assert!(response["entries"].as_array().unwrap().is_empty());
    assert!(!String::from_utf8_lossy(&output.stderr).is_empty());
    assert!(parent.join("wrong-a").is_dir());
    assert!(parent.join("wrong-b").is_dir());
    assert!(!parent.join("repo.a").exists());
}

/// Create a worktree for `branch` at `path`, stopped on an unresolved
/// conflict: `git merge side` leaves the index at stages 1–3 with `<<<<<<<` on
/// disk — the state `git add -A` would silently resolve.
fn add_conflicted_worktree(repo: &TestRepo, branch: &str, path: &Path) {
    // A `side` branch that edits the same line, to conflict against.
    fs::write(repo.root_path().join("conflict.txt"), "base\n").unwrap();
    repo.run_git(&["add", "conflict.txt"]);
    repo.run_git(&["commit", "-m", "Base edit"]);
    repo.run_git(&["checkout", "-b", "side"]);
    fs::write(repo.root_path().join("conflict.txt"), "side\n").unwrap();
    repo.run_git(&["commit", "-am", "Conflicting edit on side"]);
    repo.run_git(&["checkout", "main"]);

    repo.run_git(&["worktree", "add", "-b", branch, path.to_str().unwrap()]);
    let git = |args: &[&str]| {
        repo.git_command()
            .current_dir(path)
            .args(args.iter().copied())
            .run()
            .unwrap()
    };
    fs::write(path.join("conflict.txt"), "theirs\n").unwrap();
    git(&["commit", "-am", "Conflicting edit on branch"]);
    // Conflicts: both sides changed the same line.
    git(&["merge", "side"]);

    let unmerged = git(&["diff", "--name-only", "--diff-filter=U"]);
    assert_eq!(
        String::from_utf8_lossy(&unmerged.stdout).trim(),
        "conflict.txt",
        "setup must leave an unresolved conflict in the index"
    );
}

/// Regression: `--commit` stages with `git add -A` before committing, and
/// `git add -A` collapses an unmerged path's index stages — resolving the
/// conflict as far as the index is concerned while `<<<<<<<` is still on disk,
/// and taking git's own refusal to commit with it. So relocate would commit
/// the markers and leave a broken merge looking finished.
#[rstest]
fn test_relocate_refuses_unmerged_paths(repo: TestRepo) {
    let parent = worktree_parent(&repo);
    let wrong_path = parent.join("wrong-location");
    add_conflicted_worktree(&repo, "feature", &wrong_path);
    let head_before = repo.head_sha_in(&wrong_path);

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "--commit"],
        None
    ));

    assert_eq!(
        repo.head_sha_in(&wrong_path),
        head_before,
        "the refusal must leave HEAD alone; committing here would commit the conflict markers"
    );
    assert!(
        wrong_path.exists() && !parent.join("repo.feature").exists(),
        "the conflicted worktree must stay put rather than move on an uncommitted conflict"
    );
    assert!(
        fs::read_to_string(wrong_path.join("conflict.txt"))
            .unwrap()
            .contains("<<<<<<<"),
        "the conflict must be left for the user to resolve, markers intact"
    );
}

/// An unresolved conflict is a per-worktree blocker the user must fix by hand,
/// like a locked worktree — so it skips that worktree with a stable JSON
/// `reason` and relocates the rest, rather than failing the whole run.
#[rstest]
fn test_relocate_unmerged_skips_only_that_worktree(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // One worktree stopped on a conflict, one merely dirty (index clean).
    let conflicted_path = parent.join("wrong-conflicted");
    add_conflicted_worktree(&repo, "conflicted", &conflicted_path);
    let clean_path = parent.join("wrong-clean");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "clean",
        clean_path.to_str().unwrap(),
    ]);
    fs::write(clean_path.join("dirty.txt"), "uncommitted").unwrap();

    fs::write(
        repo.test_config_path(),
        r#"
[commit.generation]
command = "cat >/dev/null && echo 'chore: auto-commit before relocate'"
"#,
    )
    .unwrap();

    let output = repo
        .wt_command()
        .args(["step", "relocate", "--commit", "--format=json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "one conflicted worktree must not fail the whole run; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");

    let commits = parsed["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0]["branch"], "clean");
    assert_eq!(
        commits[0]["commit"],
        repo.git_output(&["rev-parse", "clean"])
    );

    let skipped = parsed["skipped"].as_array().expect("skipped array");
    assert!(
        skipped
            .iter()
            .any(|s| s["branch"] == "conflicted" && s["reason"] == "unmerged"),
        "conflicted worktree should be skipped with reason \"unmerged\": {parsed}"
    );
    let entries = parsed["entries"].as_array().expect("entries array");
    assert!(
        entries.iter().any(|e| e["branch"] == "clean"),
        "the dirty-but-committable sibling should still relocate: {parsed}"
    );

    // The conflicted worktree stayed put with its conflict; the sibling moved.
    assert!(
        conflicted_path.exists(),
        "conflicted worktree should not move"
    );
    assert!(
        parent.join("repo.clean").exists() && !clean_path.exists(),
        "clean worktree should have relocated"
    );
}

/// Test that --clobber backs up non-worktree paths at target locations
#[rstest]
fn test_relocate_clobber_backs_up(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create a worktree at a non-standard location
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    // Create a directory at the expected location (non-worktree blocker)
    let expected_path = parent.join("repo.feature");
    fs::create_dir_all(&expected_path).unwrap();
    fs::write(expected_path.join("existing-file.txt"), "existing content").unwrap();

    // Relocate with --clobber should backup and move
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "--clobber"],
        None
    ));

    // Verify the worktree was moved
    assert!(
        expected_path.exists(),
        "Worktree should be at expected location: {}",
        expected_path.display()
    );
    assert!(
        !wrong_path.exists(),
        "Original path should no longer exist: {}",
        wrong_path.display()
    );

    // Verify backup exists (with timestamp suffix)
    let backup_exists = fs::read_dir(&parent)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.starts_with("repo.feature.bak.")
        });
    assert!(backup_exists, "Backup directory should exist");
}

/// Regression: when the computed backup path already exists, relocate
/// --clobber falls back to the next free `-N` name rather than overwriting it.
/// (Matches the `wt switch --clobber` contract — see
/// test_switch_clobber_falls_back_when_backup_taken.)
#[rstest]
fn test_relocate_clobber_falls_back_when_backup_taken(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create a worktree at a non-standard location.
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    // Blocker file at the expected destination.
    let expected_path = parent.join("repo.feature");
    fs::write(&expected_path, "blocker contents").unwrap();

    // Pre-create the backup path relocate would compute. TEST_EPOCH pins the
    // timestamp suffix so this name is deterministic.
    // TEST_EPOCH=1735776000 -> 2025-01-02 00:00:00 UTC
    let taken = parent.join("repo.feature.bak.20250102-000000");
    fs::write(&taken, "existing backup").unwrap();

    let output = make_snapshot_cmd(&repo, "step", &["relocate", "--clobber"], None)
        .output()
        .expect("relocate should run");
    assert!(
        output.status.success(),
        "relocate must fall back to a free backup name; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The worktree was moved to the expected location.
    assert!(
        expected_path.is_dir(),
        "Worktree should be at expected location: {}",
        expected_path.display()
    );

    // The pre-existing backup is untouched; the blocker moved to the -2 name.
    assert_eq!(
        fs::read_to_string(&taken).unwrap(),
        "existing backup",
        "existing backup must not be overwritten"
    );
    let fallback = parent.join("repo.feature.bak.20250102-000000-2");
    assert_eq!(
        fs::read_to_string(&fallback).unwrap(),
        "blocker contents",
        "blocker file must move to the -2 fallback name"
    );
}

/// Test that --clobber refuses to clobber an existing worktree
#[rstest]
fn test_relocate_clobber_refuses_worktree(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create worktree alpha at a non-standard location
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "alpha",
        wrong_path.to_str().unwrap(),
    ]);

    // Create another worktree beta at alpha's expected location
    let expected_path = parent.join("repo.alpha");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "beta",
        expected_path.to_str().unwrap(),
    ]);

    // Relocate with --clobber should still skip (can't clobber a worktree)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "--clobber", "alpha"],
        None
    ));

    // Verify alpha was NOT moved (beta still occupies the target)
    assert!(
        wrong_path.exists(),
        "alpha should still be at wrong location: {}",
        wrong_path.display()
    );
}

/// Test relocating specific worktrees by branch name
#[rstest]
fn test_relocate_specific_branch(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create two worktrees at non-standard locations
    let wrong_path1 = parent.join("wrong-location-1");
    let wrong_path2 = parent.join("wrong-location-2");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature1",
        wrong_path1.to_str().unwrap(),
    ]);
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature2",
        wrong_path2.to_str().unwrap(),
    ]);

    // Relocate only feature1
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "feature1"],
        None
    ));

    // Verify only feature1 was moved
    let expected_path1 = parent.join("repo.feature1");
    assert!(
        expected_path1.exists(),
        "feature1 should be at expected path: {}",
        expected_path1.display()
    );
    assert!(
        wrong_path2.exists(),
        "feature2 should still be at wrong path: {}",
        wrong_path2.display()
    );
}

/// Test relocating main worktree with non-default branch (create + switch)
#[rstest]
fn test_relocate_main_worktree(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Switch main worktree to a feature branch
    repo.run_git(&["checkout", "-b", "feature"]);

    // Relocate should create worktree for feature and switch main to default branch
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "step", &["relocate"], None));

    // Verify new worktree was created
    let expected_path = parent.join("repo.feature");
    assert!(
        expected_path.exists(),
        "Feature worktree should be created at: {}",
        expected_path.display()
    );

    // Verify main worktree is now on default branch
    let output = repo
        .git_command()
        .args(["branch", "--show-current"])
        .run()
        .unwrap();
    let current_branch = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        current_branch.trim(),
        "main",
        "Main worktree should be on default branch"
    );
}

/// The template maps branch `repo` to the main worktree's directory, which
/// stays put when main relocates, while main's branch `feat` targets the
/// directory `repo` stands in. Neither can move: `repo` isn't parked in staging
/// and then moved inside the main worktree.
#[rstest]
fn test_relocate_target_is_main_worktree(mut repo: TestRepo) {
    let parent = worktree_parent(&repo);
    repo.run_git(&["checkout", "-b", "feat"]);
    let linked = repo.add_worktree_at_path("repo", &parent.join("feat"));
    repo.write_test_config("worktree-path = \"{{ repo_path }}/../{{ branch }}\"\n");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "feat", "repo"],
        None
    ));

    assert_branch_at(&repo, repo.root_path(), "feat");
    assert_branch_at(&repo, &linked, "repo");
}

/// Regression: a branch literally named `-foo` (creatable via `git
/// update-ref refs/heads/-foo HEAD`) must round-trip through main worktree
/// relocation without `git worktree add` parsing the ref as a flag.
/// Without `--end-of-options`, the `worktree add` call would fail with
/// `unknown switch 'o'`.
#[rstest]
fn test_relocate_main_worktree_hyphen_prefixed_branch(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // `git checkout -b -- -foo` is rejected by modern git, but `update-ref`
    // happily writes the ref, then `symbolic-ref` moves HEAD onto it.
    repo.run_git(&["update-ref", "refs/heads/-foo", "HEAD"]);
    repo.run_git(&["symbolic-ref", "HEAD", "refs/heads/-foo"]);

    let output = repo
        .wt_command()
        .args(["step", "relocate"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "relocate must succeed with a hyphen-prefixed branch; \
         stdout: {stdout}\nstderr: {stderr}"
    );

    let expected_path = parent.join("repo.-foo");
    assert!(
        expected_path.exists(),
        "worktree for `-foo` should be created at: {}",
        expected_path.display()
    );
}

/// Test swap scenario: two worktrees at each other's expected locations
///
/// When alpha is at repo.beta and beta is at repo.alpha, relocate
/// automatically handles the swap via a temporary location.
#[rstest]
fn test_relocate_swap(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create worktrees at each other's expected locations
    // alpha at repo.beta (where beta should go)
    // beta at repo.alpha (where alpha should go)
    let path_for_beta = parent.join("repo.beta");
    let path_for_alpha = parent.join("repo.alpha");

    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "alpha",
        path_for_beta.to_str().unwrap(), // alpha at beta's expected location
    ]);
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "beta",
        path_for_alpha.to_str().unwrap(), // beta at alpha's expected location
    ]);

    // Relocate resolves the swap via temp location
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "step", &["relocate"], None));

    // Verify both are now at their expected locations
    assert_branch_at(&repo, &path_for_alpha, "alpha");
    assert_branch_at(&repo, &path_for_beta, "beta");
    assert_staging_empty(&repo);
}

/// Every move, the temporary one of a swap included, is followed by a stop of
/// the moved worktree's fsmonitor daemon at its new path. On Linux a daemon left
/// running keeps watching the old path, so `git status` misses later edits and
/// `wt remove` deletes them as clean. A stop before the move would leave time for
/// another `git status` to start a daemon at the old path.
///
/// A `git` shim on `PATH` logs each move's destination and each stop's worktree,
/// so the test doesn't need a Git with an fsmonitor daemon for this platform.
#[rstest]
#[cfg(unix)]
fn test_relocate_stops_fsmonitor_after_each_move(repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let parent = worktree_parent(&repo);
    for (branch, at) in [("alpha", "repo.beta"), ("beta", "repo.alpha")] {
        let path = parent.join(at);
        repo.run_git(&["worktree", "add", "-b", branch, path.to_str().unwrap()]);
    }

    let scratch = crate::common::test_tempdir();
    let log = scratch.path().join("log");
    let bin_dir = scratch.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    let shim = bin_dir.join("git");
    fs::write(
        &shim,
        format!(
            r#"#!/bin/sh
case "$1 $2" in
  'fsmonitor--daemon stop')
    echo "stop $(basename "$(pwd)")" >> {log}
    exit 0 ;;
  'worktree move')
    echo "move $(basename "$4")" >> {log} ;;
esac
exec {real_git} "$@"
"#,
            log = shell_escape::unix::escape(log.to_string_lossy()),
            real_git = shell_escape::unix::escape(which::which("git").unwrap().to_string_lossy()),
        ),
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cmd = repo.wt_command();
    crate::common::prepend_path(&mut cmd, &bin_dir);
    let output = cmd.args(["step", "relocate"]).output().unwrap();
    assert!(
        output.status.success(),
        "wt step relocate failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    insta::assert_snapshot!(fs::read_to_string(&log).unwrap(), @"
    move 0-beta
    stop 0-beta
    move repo.alpha
    stop repo.alpha
    move repo.beta
    stop repo.beta
    ");
}

/// A skipped worktree keeps its directory, so one whose target that
/// directory is gets skipped too, down a chain: `gamma`'s target is a plain
/// directory (no `--clobber`), `gamma` sits at `beta`'s target, and `beta` at
/// `alpha`'s. Named in this order, `alpha` and `beta` are judged before the
/// skips that block them, so planning repeats until a pass skips nothing.
#[rstest]
fn test_relocate_blocked_occupant_skips_chain(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // alpha lives at a non-standard location and wants repo.alpha.
    let wrong_alpha = parent.join("aaa-alpha");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "alpha",
        wrong_alpha.to_str().unwrap(),
    ]);

    // beta occupies alpha's expected path (repo.alpha) and wants repo.beta.
    let path_alpha = parent.join("repo.alpha");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "beta",
        path_alpha.to_str().unwrap(),
    ]);

    // gamma occupies beta's expected path (repo.beta) and wants repo.gamma.
    let path_beta = parent.join("repo.beta");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "gamma",
        path_beta.to_str().unwrap(),
    ]);

    // Block gamma's target (repo.gamma) with a plain, non-worktree directory.
    let path_gamma = parent.join("repo.gamma");
    fs::create_dir_all(&path_gamma).unwrap();
    fs::write(path_gamma.join("blocker.txt"), "blocker").unwrap();

    // All three are skipped; the command must succeed and strand nothing.
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "alpha", "beta", "gamma"],
        None
    ));

    // Every worktree stays put — none stranded in staging or misplaced into an
    // occupied target.
    assert_branch_at(&repo, &wrong_alpha, "alpha");
    assert_branch_at(&repo, &path_alpha, "beta");
    assert_branch_at(&repo, &path_beta, "gamma");
    assert_staging_empty(&repo);
}

/// Test relocating multiple worktrees shows compact output
#[rstest]
fn test_relocate_multiple(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create 5 worktrees at non-standard locations
    for i in 1..=5 {
        let wrong_path = parent.join(format!("wrong-{i}"));
        repo.run_git(&[
            "worktree",
            "add",
            "-b",
            &format!("feature-{i}"),
            wrong_path.to_str().unwrap(),
        ]);
    }

    // Relocate all
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "step", &["relocate"], None));

    // Verify all were moved
    for i in 1..=5 {
        let expected_path = parent.join(format!("repo.feature-{i}"));
        assert!(
            expected_path.exists(),
            "feature-{i} should be at expected path: {}",
            expected_path.display()
        );
    }
}

/// The default template maps `fix/ui` and `fix-ui` to one path. The first
/// branch named keeps it, even after `old` vacates it, and the other is
/// skipped rather than moved inside the first's directory.
#[rstest]
fn test_relocate_same_target_skips_later_branch(repo: TestRepo) {
    let parent = worktree_parent(&repo);
    let target = parent.join("repo.fix-ui");
    let elsewhere_1 = parent.join("elsewhere-1");
    let elsewhere_2 = parent.join("elsewhere-2");
    for (branch, path) in [
        ("old", &target),
        ("fix/ui", &elsewhere_1),
        ("fix-ui", &elsewhere_2),
    ] {
        repo.run_git(&["worktree", "add", "-b", branch, path.to_str().unwrap()]);
    }

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "old", "fix/ui", "fix-ui"],
        None
    ));

    assert_branch_at(&repo, &parent.join("repo.old"), "old");
    assert_branch_at(&repo, &target, "fix/ui");
    assert_branch_at(&repo, &elsewhere_2, "fix-ui");
}

/// Test that template expansion errors are reported gracefully
#[rstest]
fn test_relocate_template_error(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create a worktree at a non-standard location
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    // Configure an invalid template with a non-existent variable
    let worktrunk_config = r#"
worktree-path = "{{ nonexistent_variable }}"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    // Relocate should warn about template error and skip
    // Filter to just "feature" to avoid noise from other worktrees
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "feature"],
        None
    ));

    // Verify the worktree was NOT moved (skipped due to template error)
    assert!(
        wrong_path.exists(),
        "Worktree should not be moved when template fails: {}",
        wrong_path.display()
    );
}

/// Regression test: the human-readable summary count must include
/// template-error branches, matching the `--format=json` skip set.
///
/// When a valid candidate and a template-error branch coexist, the JSON path
/// folds template errors into `all_skipped` but the human summary previously
/// counted only validation/executor skips, undercounting by the number of
/// template errors. The template here fails only for branch `bad` (via a
/// branch-gated undefined variable) while `good` expands cleanly, so relocate
/// moves `good` and skips `bad`.
#[rstest]
fn test_relocate_template_error_counted_in_summary(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // `good`: a mismatched worktree that will relocate successfully.
    let good_wrong = parent.join("good-wrong");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "good",
        good_wrong.to_str().unwrap(),
    ]);
    // `bad`: a worktree whose template expansion fails.
    let bad_path = parent.join("bad-loc");
    repo.run_git(&["worktree", "add", "-b", "bad", bad_path.to_str().unwrap()]);

    // Template errors only for branch `bad`; `good` renders the standard path.
    let worktrunk_config = "worktree-path = \"{% if branch == 'bad' %}{{ undefined_var }}{% endif %}{{ repo_path }}/../{{ repo }}.{{ branch }}\"\n";
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    let output = repo
        .wt_command()
        .args(["step", "relocate"])
        .output()
        .unwrap();
    assert!(output.status.success(), "relocate should succeed");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Relocated 1 worktree, skipped 1 worktree"),
        "summary must count the template-error branch as skipped; stderr was:\n{stderr}"
    );

    // `good` relocated to its expected sibling path; `bad` untouched.
    assert!(
        parent.join("repo.good").exists(),
        "good should have relocated"
    );
    assert!(
        bad_path.exists(),
        "bad should be untouched (template error)"
    );
}

/// Regression test: main worktree relocation must surface a failed
/// `git switch <default_branch>` rather than silently claiming success.
///
/// Setup engineers a state where `worktrunk.default-branch` is set to a
/// branch that does not exist locally. `Repository::default_branch()`
/// trusts the persisted value (validation happens downstream), so
/// `wt step relocate` proceeds into `move_main_worktree`, which tries
/// `git switch <nonexistent-branch>`. Before the fix, `Cmd::run()`
/// returned `Ok(Output { status: non-zero, .. })` and the `?` operator
/// didn't propagate it, so relocate printed "Relocated main ..." even
/// though nothing happened.
///
/// After the fix: non-zero exit bails with the git stderr, exit code is
/// non-zero, and the main worktree stays at its original path.
#[rstest]
fn test_relocate_main_worktree_checkout_failure_surfaces(repo: TestRepo) {
    let parent = worktree_parent(&repo);
    let repo_path = repo.root_path().to_path_buf();

    // Switch main worktree to a non-default branch so it becomes a
    // relocation candidate (expected path = repo.feature, not repo).
    repo.run_git(&["checkout", "-b", "feature"]);

    // Point worktrunk's default-branch cache at a branch that doesn't
    // resolve locally. `default_branch()` now returns this value without
    // validating it, so relocate's preflight does NOT bail and the main
    // worktree code path runs `git switch nonexistent-branch-xyz`.
    repo.run_git(&[
        "config",
        "worktrunk.default-branch",
        "nonexistent-branch-xyz",
    ]);

    let output = repo
        .wt_command()
        .args(["step", "relocate"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !output.status.success(),
        "relocate must fail when checkout of default branch fails; \
         stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stderr.contains("Relocated"),
        "relocate must not claim success after a failed checkout; \
         stdout: {stdout}\nstderr: {stderr}"
    );

    // Main worktree is untouched - still at repo_path, still on feature.
    assert!(
        repo_path.exists(),
        "main worktree path should still exist: {}",
        repo_path.display()
    );
    let expected_path = parent.join("repo.feature");
    assert!(
        !expected_path.exists(),
        "relocate must not create the new worktree path after checkout \
         failure: {}",
        expected_path.display()
    );

    let branch_output = repo
        .git_command()
        .args(["branch", "--show-current"])
        .run()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&branch_output.stdout).trim(),
        "feature",
        "main worktree branch should be unchanged after failed checkout"
    );
}

/// Test that empty default branch is detected early with actionable error.
///
/// Engineers a state where detection genuinely fails (no remote, no
/// standard branch names, no init.defaultBranch) so `default_branch()`
/// returns None — relocate's preflight bails with a clear setup hint.
#[rstest]
fn test_relocate_empty_default_branch(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    // Create a worktree at a non-standard location on a branch with a
    // non-standard name, then rename `main` to another non-standard name
    // and remove the remote. With no remote, no main/master/develop/trunk,
    // and no init.defaultBranch, detection has nothing to go on.
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);
    repo.run_git(&["branch", "-m", "main", "trunk-a"]);
    repo.run_git(&["remote", "remove", "origin"]);

    // Relocate should fail early with helpful error
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "step", &["relocate"], None));
}

/// `step relocate --dry-run --format=json` lists planned moves with from/to paths.
#[rstest]
fn test_relocate_dry_run_json(repo: TestRepo) {
    let parent = worktree_parent(&repo);
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    let output = repo
        .wt_command()
        .args(["step", "relocate", "--dry-run", "--format=json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "relocate dry-run JSON should succeed"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");

    assert_eq!(parsed["dry_run"], true);
    let entries = parsed["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["branch"], "feature");
    assert!(
        entries[0]["from"]
            .as_str()
            .unwrap()
            .ends_with("wrong-location")
    );
    assert!(entries[0]["to"].as_str().unwrap().ends_with("repo.feature"));

    assert_eq!(
        parsed["skipped"].as_array().expect("skipped array").len(),
        0
    );

    // Dry run did not move
    assert!(wrong_path.exists());
}

/// `step relocate --format=json` after execution emits per-branch records and
/// distinguishes relocated vs skipped (with stable `reason` codes).
#[rstest]
fn test_relocate_json_with_skip(repo: TestRepo) {
    let repo_path = repo.root_path().to_path_buf();
    // Switch the main worktree to a feature branch so it becomes a relocation
    // candidate, then dirty it. A dirty main worktree is skipped because its
    // relocation runs `git switch`, which won't switch over dirty state.
    repo.run_git(&["checkout", "-b", "feature"]);
    fs::write(repo_path.join("dirty.txt"), "uncommitted").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "relocate", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "relocate JSON should succeed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");

    assert_eq!(parsed["dry_run"], false);
    let entries = parsed["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 0);

    let skipped = parsed["skipped"].as_array().expect("skipped array");
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0]["branch"], "feature");
    assert_eq!(skipped[0]["reason"], "uncommitted");
}

/// `step relocate --format=json` after a successful execution emits the
/// per-branch `entries` array with `from` / `to` paths.
#[rstest]
fn test_relocate_executes_json(repo: TestRepo) {
    let parent = worktree_parent(&repo);
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    let output = repo
        .wt_command()
        .args(["step", "relocate", "--format=json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "relocate JSON should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");

    assert_eq!(parsed["dry_run"], false);
    let entries = parsed["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["branch"], "feature");
    assert!(
        entries[0]["from"]
            .as_str()
            .unwrap()
            .ends_with("wrong-location")
    );
    assert!(entries[0]["to"].as_str().unwrap().ends_with("repo.feature"));

    // The actual move should have happened.
    assert!(!wrong_path.exists());
    assert!(parent.join("repo.feature").exists());
}

/// `step relocate --format=json` surfaces template-expansion failures as
/// `skipped` entries with `reason: "template_error"` rather than silently
/// reporting an empty success — automation needs to detect a broken config.
#[rstest]
fn test_relocate_template_error_json(repo: TestRepo) {
    let parent = worktree_parent(&repo);
    // Add a worktree so something exists to evaluate the template against.
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    // Reference an undefined template variable to force expansion failure.
    let worktrunk_config = r#"
worktree-path = "../{{ undefined_var }}.{{ branch }}"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    let output = repo
        .wt_command()
        .args(["step", "relocate", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "relocate JSON should succeed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");

    let skipped = parsed["skipped"].as_array().expect("skipped array");
    assert!(
        skipped.iter().any(|s| s["reason"] == "template_error"),
        "template_error skip missing from JSON: {parsed}"
    );
}

/// Relocating a worktree the user is standing inside preserves their
/// subdirectory position, routing the `cd` through the same
/// `resolve_subdir_in_target` helper as `switch`/`remove` (issue #3343 unify).
///
/// Ignored on Windows: subdir preservation only fires when the cwd is inside the
/// moving worktree — which is exactly when `git worktree move` (a directory
/// rename) fails with a sharing violation, because a live process holds that cwd.
/// Unlike `remove` (where shell integration cds to main before removing), a real
/// Windows user hits this too: their shell holds the cwd across the move. So the
/// preservation path is reachable, and testable, only on Unix.
#[rstest]
#[case::success(false)]
#[case::directive_failure(true)]
#[cfg_attr(windows, ignore)]
fn test_relocate_preserves_subdir(repo: TestRepo, #[case] directive_failure: bool) {
    let parent = worktree_parent(&repo);
    let (cd_path, _guard) = directive_file();

    // Create a worktree at a non-standard location, with a subdirectory the
    // user is working in.
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);
    let subdir = Path::new("apps").join("gateway");
    fs::create_dir_all(wrong_path.join(&subdir)).unwrap();
    fs::write(wrong_path.join(&subdir).join("dirty.txt"), "new work").unwrap();

    let mut cmd = repo.wt_command();
    if directive_failure {
        fs::remove_file(&cd_path).unwrap();
        fs::create_dir(&cd_path).unwrap();
    }
    configure_directive_file(&mut cmd, &cd_path);
    cmd.args(["step", "relocate", "--commit", "--format=json"])
        .current_dir(wrong_path.join(&subdir));

    let output = cmd.output().unwrap();
    assert_eq!(output.status.success(), !directive_failure, "{output:?}");
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let entries = response["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["branch"], "feature");
    let commits = response["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0]["branch"], "feature");
    assert_eq!(
        commits[0]["commit"],
        repo.git_output(&["rev-parse", "feature"])
    );
    assert!(parent.join("repo.feature").join(&subdir).is_dir());
    if directive_failure {
        assert!(!String::from_utf8_lossy(&output.stderr).is_empty());
        return;
    }

    // The cd directive should land in the equivalent subdirectory of the
    // worktree's new location, not at its root.
    let cd_content = fs::read_to_string(&cd_path).unwrap_or_default();
    let expected_subdir = parent.join("repo.feature").join(&subdir);
    let expected_str = expected_subdir.to_string_lossy();
    assert!(
        cd_content.contains(&*expected_str),
        "CD file should contain relocated subdirectory path {expected_str}, got: {cd_content}"
    );
}

/// A shell using the retired single-file protocol cannot follow a
/// relocated current worktree. The relocation still succeeds, but it must
/// explain that the wrapper is stale and how to repair it rather than silently
/// leaving the shell in the renamed-away directory.
///
/// Ignored on Windows for the same reason as the adjacent subdirectory test:
/// relocating a worktree while this process holds its cwd there fails with a
/// sharing violation before the directive-warning path is reachable.
#[rstest]
#[cfg_attr(windows, ignore)]
fn test_relocate_current_with_retired_wrapper_warns(repo: TestRepo) {
    let parent = worktree_parent(&repo);
    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    let directive_dir = worktrunk::testing::tempdir().unwrap();
    let retired_path = directive_dir.path().join("directive");
    fs::write(&retired_path, "").unwrap();

    let output = repo
        .wt_command()
        .env("WORKTRUNK_DIRECTIVE_FILE", &retired_path)
        .args(["step", "relocate"])
        .current_dir(&wrong_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "relocation should still succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!wrong_path.exists(), "the old worktree path should be gone");
    assert!(
        parent.join("repo.feature").exists(),
        "the worktree should reach its expected path"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("shell wrapper is out of date"),
        "the stale wrapper must not fail silently:\n{stderr}"
    );
    assert!(
        stderr.contains("wt config shell install"),
        "the warning must include the repair action:\n{stderr}"
    );
    assert_eq!(
        fs::read_to_string(&retired_path).unwrap(),
        "",
        "wt must never write to the retired directive file"
    );
}

/// An argument naming no worktree is an error. Matching it against branch names
/// alone left a typo filtering everything out, and the empty result rendered as
/// "All worktrees are at expected paths" — a success message for a no-op.
#[rstest]
fn step_relocate_rejects_unknown_worktree(repo: TestRepo) {
    let output = repo
        .wt_command()
        .args(["step", "relocate", "--dry-run", "no-such-worktree"])
        .output()
        .unwrap();

    assert!(!output.status.success(), "an unknown argument should fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("No branch or worktree named"),
        "expected an unmatched-selector error, got: {stderr}"
    );
}

/// A detached worktree can be named by path but has no expected path to move
/// to — the `worktree-path` template is written over the branch name. Naming
/// one is an error rather than an empty filter reported as success.
#[rstest]
fn step_relocate_rejects_detached_worktree(mut repo: TestRepo) {
    repo.add_worktree("feature-detached");
    repo.detach_head_in_worktree("feature-detached");

    let output = repo
        .wt_command()
        .args(["step", "relocate", "--dry-run", "../repo.feature-detached"])
        .output()
        .unwrap();

    assert!(!output.status.success(), "a detached worktree should fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("detached"),
        "expected a detached-worktree error, got: {stderr}"
    );
}

/// A worktree whose directory is gone still resolves by branch, but git has
/// marked it prunable and there is nothing left to move. Naming one is an error
/// rather than an empty filter reported as success.
#[rstest]
fn step_relocate_rejects_prunable_worktree(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-gone");
    fs::remove_dir_all(&worktree_path).unwrap();

    let output = repo
        .wt_command()
        .args(["step", "relocate", "--dry-run", "feature-gone"])
        .output()
        .unwrap();

    assert!(!output.status.success(), "a prunable worktree should fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("it is stale"),
        "expected a prunable-worktree error, got: {stderr}"
    );
}

/// A swap moves one worktree through a temporary location. The shell of a user
/// standing in either worktree must follow its branch to the new path, whichever
/// of the two takes the temporary route.
///
/// Ignored on Windows for the same reason as `test_relocate_preserves_subdir`.
#[rstest]
#[case::in_alpha("alpha")]
#[case::in_beta("beta")]
#[cfg_attr(windows, ignore)]
fn test_relocate_swap_moves_shell_with_its_branch(repo: TestRepo, #[case] standing_in: &str) {
    let parent = worktree_parent(&repo);
    let (cd_path, _guard) = directive_file();

    // alpha sits at beta's expected path and beta at alpha's.
    let path_for_beta = parent.join("repo.beta");
    let path_for_alpha = parent.join("repo.alpha");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "alpha",
        path_for_beta.to_str().unwrap(),
    ]);
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "beta",
        path_for_alpha.to_str().unwrap(),
    ]);

    let (cwd, expected) = if standing_in == "alpha" {
        (&path_for_beta, &path_for_alpha)
    } else {
        (&path_for_alpha, &path_for_beta)
    };

    let mut cmd = repo.wt_command();
    configure_directive_file(&mut cmd, &cd_path);
    cmd.args(["step", "relocate"]).current_dir(cwd);
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "wt step relocate failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let cd_content = fs::read_to_string(&cd_path).unwrap_or_default();
    assert_eq!(
        cd_content.trim(),
        expected.to_string_lossy(),
        "the shell should follow {standing_in} to its new path"
    );
}

/// Relocating the main worktree's branch must not move a shell that stands in a
/// different worktree nested inside the main one, as the
/// `.worktrees/{{ branch | sanitize }}` layout produces.
#[rstest]
fn test_relocate_main_leaves_shell_in_nested_worktree(repo: TestRepo) {
    let root = repo.root_path().to_path_buf();
    let (cd_path, _guard) = directive_file();
    fs::write(
        repo.test_config_path(),
        "worktree-path = \".worktrees/{{ branch | sanitize }}\"\n",
    )
    .unwrap();
    fs::write(root.join(".git/info/exclude"), ".worktrees\n").unwrap();

    // `other` is already at its expected nested path; the main worktree is on
    // `feature`, so relocate moves `feature` out to `.worktrees/feature`.
    let other_path = root.join(".worktrees").join("other");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "other",
        other_path.to_str().unwrap(),
    ]);
    repo.run_git(&["checkout", "-b", "feature"]);

    let mut cmd = repo.wt_command();
    configure_directive_file(&mut cmd, &cd_path);
    cmd.args(["step", "relocate"]).current_dir(&other_path);
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "wt step relocate failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(root.join(".worktrees").join("feature").exists());

    let cd_content = fs::read_to_string(&cd_path).unwrap_or_default();
    assert_eq!(
        cd_content.trim(),
        "",
        "the shell in `other` should stay put, not follow `feature`"
    );
}

/// A worktree whose target lies inside another pending worktree waits for
/// that one to leave. `b` sits at `wt/a`, a path its branch doesn't name, and
/// `a/y`, though named first, waits until `b` has moved on to `wt/b` before
/// moving to `wt/a/y`. Moving `a/y` first would put it inside `b`.
#[rstest]
fn test_relocate_waits_for_worktree_holding_target(mut repo: TestRepo) {
    let parent = worktree_parent(&repo);
    repo.add_worktree_at_path("b", &parent.join("wt/a"));
    let elsewhere = repo.add_worktree_at_path("a/y", &parent.join("elsewhere"));
    fs::write(elsewhere.join("untracked.txt"), "untracked").unwrap();
    repo.write_test_config("worktree-path = \"../wt/{{ branch }}\"\n");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "a/y", "b"],
        None
    ));

    let nested = parent.join("wt/a/y");
    assert_branch_at(&repo, &nested, "a/y");
    assert!(nested.join("untracked.txt").exists());
    assert_branch_at(&repo, &parent.join("wt/b"), "b");
    let list = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(!list.contains("prunable"), "{list}");
}

/// A target inside another candidate's target waits for that one to arrive.
/// The template strips `feature/`, so `foo/bar` targets `wt/foo/bar`, inside
/// `feature/foo`'s `wt/foo`. Named first, `foo/bar` still moves last: moving it
/// first would create `wt/foo` and leave `feature/foo` no way in. And
/// `feature/foo` sits inside `outer`, which waits for it to move out.
#[rstest]
fn test_relocate_places_enclosing_target_first(mut repo: TestRepo) {
    let parent = worktree_parent(&repo);
    repo.add_worktree_at_path("outer", &parent.join("wt/outer-old"));
    repo.add_worktree_at_path("feature/foo", &parent.join("wt/outer-old/ff"));
    repo.add_worktree_at_path("foo/bar", &parent.join("elsewhere"));
    repo.write_test_config("worktree-path = \"../wt/{{ branch | replace('feature/', '') }}\"\n");

    let output = make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "foo/bar", "feature/foo", "outer"],
        None,
    )
    .output()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_branch_at(&repo, &parent.join("wt/foo"), "feature/foo");
    assert_branch_at(&repo, &parent.join("wt/foo/bar"), "foo/bar");
    assert_branch_at(&repo, &parent.join("wt/outer"), "outer");
    let list = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(!list.contains("prunable"), "{list}");
}

/// A target that exists only once an earlier move has landed is skipped, not
/// moved into: `feature/foo`'s checkout brings a tracked `bar` directory to
/// `wt/foo`, where the template puts `foo/bar`.
#[rstest]
fn test_relocate_skips_target_an_earlier_move_filled(mut repo: TestRepo) {
    let parent = worktree_parent(&repo);
    let foo = repo.add_worktree_at_path("feature/foo", &parent.join("ff"));
    fs::create_dir(foo.join("bar")).unwrap();
    fs::write(foo.join("bar/file.txt"), "tracked").unwrap();
    repo.run_git_in(&foo, &["add", "bar"]);
    repo.run_git_in(&foo, &["commit", "-m", "add bar"]);
    let bar = repo.add_worktree_at_path("foo/bar", &parent.join("fb"));
    repo.write_test_config("worktree-path = \"../wt/{{ branch | replace('feature/', '') }}\"\n");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "foo/bar", "feature/foo"],
        None
    ));

    assert_branch_at(&repo, &parent.join("wt/foo"), "feature/foo");
    assert_branch_at(&repo, &bar, "foo/bar");
}

/// Relocate never moves a worktree into a directory that is already there:
/// with `a` and `b` at each other's targets, a leftover directory at `a`'s
/// staging slot fails the run before anything moves.
#[rstest]
fn test_relocate_refuses_occupied_staging_slot(mut repo: TestRepo) {
    let parent = worktree_parent(&repo);
    let at_b = repo.add_worktree_at_path("a", &parent.join("wt/b"));
    let at_a = repo.add_worktree_at_path("b", &parent.join("wt/a"));
    fs::create_dir_all(repo.root_path().join(".git/wt/staging/relocate/0-a")).unwrap();
    repo.write_test_config("worktree-path = \"../wt/{{ branch }}\"\n");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "a", "b"],
        None
    ));

    assert_branch_at(&repo, &at_b, "a");
    assert_branch_at(&repo, &at_a, "b");
}

/// A worktree holding another waits for the inner one to move out, then
/// moves: `d` moves from inside `b` to `wt/d`, then `b` moves to `wt/b`.
#[rstest]
fn test_relocate_moves_worktree_once_inner_moves_out(mut repo: TestRepo) {
    let parent = worktree_parent(&repo);
    repo.add_worktree_at_path("b", &parent.join("wt/x"));
    repo.add_worktree_at_path("d", &parent.join("wt/x/d-old"));
    repo.write_test_config("worktree-path = \"../wt/{{ branch }}\"\n");

    let output = make_snapshot_cmd(&repo, "step", &["relocate", "b", "d"], None)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_branch_at(&repo, &parent.join("wt/b"), "b");
    assert_branch_at(&repo, &parent.join("wt/d"), "d");
    let list = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(!list.contains("prunable"), "{list}");
}

/// A target directory that contains a worktree is skipped, even with
/// `--clobber`: backing it up would carry that worktree along. Here the
/// worktree inside is the one being relocated, `feat` at `wt/feat/repo`.
#[rstest]
fn test_relocate_skips_target_containing_worktree(mut repo: TestRepo) {
    let parent = worktree_parent(&repo);
    let feat_path = repo.add_worktree_at_path("feat", &parent.join("wt/feat/repo"));
    repo.write_test_config("worktree-path = \"../wt/{{ branch }}\"\n");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["relocate", "--clobber", "feat"],
        None
    ));

    assert_branch_at(&repo, &feat_path, "feat");
    let list = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(!list.contains("prunable"), "{list}");
}

/// A template that nests worktrees under directories nothing has created yet
/// still relocates: `git worktree move` doesn't create leading directories, so
/// relocate creates the destination's parent first, as `wt switch --create`
/// (via `git worktree add`) does for the same template.
#[rstest]
fn test_relocate_creates_missing_parent_dirs(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    let worktrunk_config = r#"
worktree-path = "../nested/deeper/{{ branch | sanitize }}"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    let expected_path = parent.join("nested/deeper/feature");
    assert!(!expected_path.parent().unwrap().exists());

    let output = make_snapshot_cmd(&repo, "step", &["relocate", "feature"], None)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "relocate should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(!wrong_path.exists(), "old path should be gone");
    assert_branch_at(&repo, &expected_path, "feature");
}

/// When the destination's parent can't be created (a file sits where a
/// directory is needed), relocate fails clearly and leaves the worktree put.
#[rstest]
fn test_relocate_parent_dir_blocked_by_file(repo: TestRepo) {
    let parent = worktree_parent(&repo);

    let wrong_path = parent.join("wrong-location");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        wrong_path.to_str().unwrap(),
    ]);

    let worktrunk_config = r#"
worktree-path = "../blocker/{{ branch | sanitize }}"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();
    fs::write(parent.join("blocker"), "not a directory").unwrap();

    let output = make_snapshot_cmd(&repo, "step", &["relocate", "feature"], None)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "relocate should fail: {stderr}");
    assert!(stderr.contains("Failed to create"), "{stderr}");

    assert_branch_at(&repo, &wrong_path, "feature");
}
