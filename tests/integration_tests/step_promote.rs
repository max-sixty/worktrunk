//! Integration tests for `wt step promote`

#[cfg(unix)]
use crate::common::wt_bin;
use crate::common::{
    TestRepo, add_force_duplicate, configure_git_env, make_snapshot_cmd, repo,
    setup_snapshot_settings, wt_command,
};
use ansi_str::AnsiStr;
use insta_cmd::assert_cmd_snapshot;
use rstest::rstest;
use std::fs;
use std::path::Path;
use worktrunk::shell_exec::Cmd;

/// Helper to get the current branch in a directory
fn branch_name(repo: &TestRepo, dir: &std::path::Path) -> String {
    let output = repo
        .git_command()
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(dir)
        .run()
        .unwrap();
    assert!(
        output.status.success(),
        "git rev-parse failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Test promoting from another worktree (no argument)
#[rstest]
fn test_promote_from_worktree(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let feature_path = repo.add_worktree("feature");

    // Run promote from the worktree (no argument needed)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote"],
        Some(&feature_path),
    ));

    // Verify branches were exchanged
    assert_eq!(
        branch_name(&repo, repo.root_path()),
        "feature",
        "main worktree should now have feature"
    );
    assert_eq!(
        branch_name(&repo, &feature_path),
        "main",
        "other worktree should now have main"
    );
}

/// Test promoting by specifying branch name
#[rstest]
fn test_promote_with_branch_argument(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let feature_path = repo.add_worktree("feature");

    // Run promote from main worktree, specifying the branch
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote", "feature"],
        Some(repo.root_path()),
    ));

    // Verify branches were exchanged
    assert_eq!(
        branch_name(&repo, repo.root_path()),
        "feature",
        "main worktree should now have feature"
    );
    assert_eq!(
        branch_name(&repo, &feature_path),
        "main",
        "other worktree should now have main"
    );
}

/// A branch checked out in two worktrees (`git worktree add --force`) can't
/// be exchanged: git won't check it out in the main worktree while the other
/// copy holds it. Promote refuses before touching anything, here with the
/// second copy named by its path, which used to promote the first.
#[rstest]
fn test_promote_refuses_duplicate_checkout_by_path(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let first = repo.add_worktree("feature");
    let second = add_force_duplicate(&repo, "feature", "feature-copy");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote", second.to_str().unwrap()],
        Some(repo.root_path()),
    ));

    assert_eq!(branch_name(&repo, repo.root_path()), "main");
    assert_eq!(branch_name(&repo, &first), "feature");
    assert_eq!(branch_name(&repo, &second), "feature");
}

/// The other two routes to a duplicated branch: run with no argument from the
/// second copy of the target, and a default branch checked out twice.
#[rstest]
#[case::target_from_second_copy("feature")]
#[case::main_branch("main")]
fn test_promote_refuses_duplicate_checkout(mut repo: TestRepo, #[case] duplicated: &str) {
    let feature = repo.add_worktree("feature");
    let copy = add_force_duplicate(&repo, duplicated, "copy");
    let run_from = if duplicated == "feature" {
        &copy
    } else {
        &feature
    };

    let output = repo
        .wt_command()
        .args(["step", "promote"])
        .current_dir(run_from)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .to_string();
    assert!(!output.status.success(), "stderr: {stderr}");
    assert!(
        stderr.contains(&format!("{duplicated} is checked out in 2 worktrees")),
        "stderr: {stderr}"
    );

    assert_eq!(branch_name(&repo, repo.root_path()), "main");
    assert_eq!(branch_name(&repo, &feature), "feature");
    assert_eq!(branch_name(&repo, &copy), duplicated);
}

/// Test restoring canonical state
#[rstest]
fn test_promote_restore(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let feature_path = repo.add_worktree("feature");

    // First promote: feature to main worktree
    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "first promote failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify first promote worked
    assert_eq!(branch_name(&repo, repo.root_path()), "feature");

    // Restore: promote main back (now 'main' is in the other worktree)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote", "main"],
        Some(repo.root_path()),
    ));

    // Verify canonical state restored
    assert_eq!(
        branch_name(&repo, repo.root_path()),
        "main",
        "main worktree should have main again"
    );
    assert_eq!(
        branch_name(&repo, &feature_path),
        "feature",
        "other worktree should have feature again"
    );
}

/// Test when branch is already in main worktree
#[rstest]
fn test_promote_already_in_main(repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    // 'main' is already in main worktree
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote", "main"],
        Some(repo.root_path()),
    ));
}

/// Test auto-restore with no argument from main worktree (after prior promote)
#[rstest]
fn test_promote_auto_restore(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let feature_path = repo.add_worktree("feature");

    // First promote: feature to main worktree (creates mismatch)
    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "first promote failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify first promote worked
    assert_eq!(branch_name(&repo, repo.root_path()), "feature");
    assert_eq!(branch_name(&repo, &feature_path), "main");

    // Auto-restore: no argument from main worktree restores default branch
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote"],
        Some(repo.root_path()),
    ));

    // Verify canonical state restored
    assert_eq!(
        branch_name(&repo, repo.root_path()),
        "main",
        "main worktree should have main again"
    );
    assert_eq!(
        branch_name(&repo, &feature_path),
        "feature",
        "other worktree should have feature again"
    );
}

/// Test auto-restore when no argument from main worktree (already canonical)
#[rstest]
fn test_promote_no_arg_from_main(repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    // From main worktree with no arg: restores default branch (already there)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote"],
        Some(repo.root_path()),
    ));
}

/// Test error when branch has no worktree
#[rstest]
fn test_promote_branch_not_in_worktree(repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    // Create a branch but don't make a worktree for it
    repo.run_git(&["branch", "orphan"]);

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote", "orphan"],
        Some(repo.root_path()),
    ));
}

/// Test error when main worktree is dirty
#[rstest]
fn test_promote_dirty_main(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let _feature_path = repo.add_worktree("feature");

    // Make main worktree dirty
    fs::write(repo.root_path().join("dirty.txt"), "uncommitted").unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote", "feature"],
        Some(repo.root_path()),
    ));
}

/// Test error when target worktree is dirty
#[rstest]
fn test_promote_dirty_target(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let feature_path = repo.add_worktree("feature");

    // Make target worktree dirty
    fs::write(feature_path.join("dirty.txt"), "uncommitted").unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote", "feature"],
        Some(repo.root_path()),
    ));
}

/// Test that wt list shows mismatch indicator after promote
#[rstest]
fn test_promote_shows_mismatch_in_list(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let _feature_path = repo.add_worktree("feature");

    // Promote
    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "promote failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // List should show mismatch indicators
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "list",
        &[],
        Some(repo.root_path()),
    ));
}

/// Test error when run in a bare repository (no worktrees)
#[test]
fn test_promote_bare_repo_no_worktrees() {
    let test = TestRepo::bare();

    // Try to run promote in the bare repo - fails with "No worktrees found"
    let output = test
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("No worktrees found"),
        "Expected no worktrees error, got: {stderr}"
    );
}

/// Test error when run in a bare repository with worktrees
#[test]
fn test_promote_bare_repo_with_worktrees() {
    let temp_dir = worktrunk::testing::tempdir().unwrap();
    let bare_repo = temp_dir.path().join("bare.git");
    let worktree_path = temp_dir.path().join("worktree");
    let temp_clone = temp_dir.path().join("temp");

    let run_git = |dir: &std::path::Path, args: &[&str]| {
        let output = configure_git_env(Cmd::new("git"))
            .args(args.iter().copied())
            .current_dir(dir)
            .run()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };

    // Create a bare repository
    run_git(
        temp_dir.path(),
        &[
            "init",
            "--bare",
            "--initial-branch=main",
            bare_repo.to_str().unwrap(),
        ],
    );

    // The push below starts a detached `git maintenance run --auto` in the
    // bare repo, whose worktree-prune task can delete `worktrees/<name>` while
    // `git worktree add` is still creating it. receive-pack drops the
    // `GIT_CONFIG_*` env, so only the repo's own config can turn it off.
    run_git(&bare_repo, &["config", "maintenance.auto", "false"]);

    // Create a commit via a temporary clone
    run_git(
        temp_dir.path(),
        &[
            "clone",
            bare_repo.to_str().unwrap(),
            temp_clone.to_str().unwrap(),
        ],
    );
    run_git(&temp_clone, &["commit", "--allow-empty", "-m", "init"]);
    run_git(&temp_clone, &["push", "origin", "main"]);

    // Add a worktree to the bare repo
    run_git(
        &bare_repo,
        &["worktree", "add", worktree_path.to_str().unwrap(), "main"],
    );

    // Try to run promote in the bare repo - should fail with bare repo error
    let output = wt_command()
        .args(["step", "promote", "feature"])
        .current_dir(&bare_repo)
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("bare repositories"),
        "Expected bare repo error, got: {stderr}"
    );
}

/// Test error when main worktree has detached HEAD
#[rstest]
fn test_promote_detached_head_main(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let _feature_path = repo.add_worktree("feature");

    // Detach HEAD in main worktree
    repo.detach_head();

    // Promote should fail due to detached HEAD
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote", "feature"],
        Some(repo.root_path()),
    ));
}

/// Helper: commit a .gitignore in a worktree
fn commit_gitignore(repo: &TestRepo, dir: &std::path::Path, content: &str) {
    fs::write(dir.join(".gitignore"), content).unwrap();
    repo.run_git_in(dir, &["add", ".gitignore"]);
    repo.run_git_in(dir, &["commit", "-m", "add gitignore"]);
}

// ─── Swap tests ───────────────────────────────────────────────────────────

/// Both worktrees have gitignored files — verify complete bidirectional swap
#[rstest]
fn test_promote_swap_bidirectional(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let feature_path = repo.add_worktree("feature");

    let gitignore = "build/\n*.log\n";
    commit_gitignore(&repo, repo.root_path(), gitignore);
    commit_gitignore(&repo, &feature_path, gitignore);

    // Main: build/main-artifact, app.log
    fs::create_dir_all(repo.root_path().join("build")).unwrap();
    fs::write(repo.root_path().join("build/main-artifact"), "main build").unwrap();
    fs::write(repo.root_path().join("app.log"), "main log").unwrap();

    // Feature: build/feature-artifact, debug.log
    fs::create_dir_all(feature_path.join("build")).unwrap();
    fs::write(feature_path.join("build/feature-artifact"), "feature build").unwrap();
    fs::write(feature_path.join("debug.log"), "feature log").unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote", "feature"],
        Some(repo.root_path()),
    ));

    // Main worktree (now feature) should have feature's files
    assert_eq!(
        fs::read_to_string(repo.root_path().join("build/feature-artifact")).unwrap(),
        "feature build"
    );
    assert_eq!(
        fs::read_to_string(repo.root_path().join("debug.log")).unwrap(),
        "feature log"
    );
    assert!(!repo.root_path().join("build/main-artifact").exists());
    assert!(!repo.root_path().join("app.log").exists());

    // Feature worktree (now main) should have main's files
    assert_eq!(
        fs::read_to_string(feature_path.join("build/main-artifact")).unwrap(),
        "main build"
    );
    assert_eq!(
        fs::read_to_string(feature_path.join("app.log")).unwrap(),
        "main log"
    );
    assert!(!feature_path.join("build/feature-artifact").exists());
    assert!(!feature_path.join("debug.log").exists());
}

/// Only main worktree has gitignored files — they should move to the other worktree
#[rstest]
fn test_promote_swap_only_main_has_ignored(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    let gitignore = "build/\n*.log\n";
    commit_gitignore(&repo, repo.root_path(), gitignore);
    commit_gitignore(&repo, &feature_path, gitignore);

    // Only main has ignored files
    fs::create_dir_all(repo.root_path().join("build")).unwrap();
    fs::write(repo.root_path().join("build/artifact"), "main artifact").unwrap();
    fs::write(repo.root_path().join("app.log"), "main log").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Main worktree should be clean (no ignored files)
    assert!(!repo.root_path().join("build").exists());
    assert!(!repo.root_path().join("app.log").exists());

    // Feature worktree should have main's files
    assert_eq!(
        fs::read_to_string(feature_path.join("build/artifact")).unwrap(),
        "main artifact"
    );
    assert_eq!(
        fs::read_to_string(feature_path.join("app.log")).unwrap(),
        "main log"
    );
}

/// Only feature worktree has gitignored files — they should move to the main worktree
#[rstest]
fn test_promote_swap_only_feature_has_ignored(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    let gitignore = "build/\n";
    commit_gitignore(&repo, repo.root_path(), gitignore);
    commit_gitignore(&repo, &feature_path, gitignore);

    // Only feature has ignored files
    fs::create_dir_all(feature_path.join("build")).unwrap();
    fs::write(feature_path.join("build/artifact"), "feature artifact").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Main worktree should have feature's files
    assert_eq!(
        fs::read_to_string(repo.root_path().join("build/artifact")).unwrap(),
        "feature artifact"
    );

    // Feature worktree should be clean
    assert!(!feature_path.join("build").exists());
}

/// Neither worktree has gitignored files — promote should succeed without swap message
#[rstest]
fn test_promote_swap_no_ignored_files(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let _feature_path = repo.add_worktree("feature");

    // No .gitignore, no ignored files — just promote
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote", "feature"],
        Some(repo.root_path()),
    ));
}

/// Directories with nested structure are swapped correctly (deep nesting)
#[rstest]
fn test_promote_swap_nested_directories(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    let gitignore = "build/\n";
    commit_gitignore(&repo, repo.root_path(), gitignore);
    commit_gitignore(&repo, &feature_path, gitignore);

    // Main: deep nested structure
    fs::create_dir_all(repo.root_path().join("build/debug/x86/obj")).unwrap();
    fs::write(
        repo.root_path().join("build/debug/x86/obj/main.o"),
        "main object",
    )
    .unwrap();
    fs::write(repo.root_path().join("build/debug/main.bin"), "main binary").unwrap();

    // Feature: different nested structure
    fs::create_dir_all(feature_path.join("build/release/arm64")).unwrap();
    fs::write(
        feature_path.join("build/release/arm64/feature.bin"),
        "feature binary",
    )
    .unwrap();

    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Main worktree should have feature's structure
    assert_eq!(
        fs::read_to_string(repo.root_path().join("build/release/arm64/feature.bin")).unwrap(),
        "feature binary"
    );
    assert!(!repo.root_path().join("build/debug").exists());

    // Feature worktree should have main's structure
    assert_eq!(
        fs::read_to_string(feature_path.join("build/debug/x86/obj/main.o")).unwrap(),
        "main object"
    );
    assert_eq!(
        fs::read_to_string(feature_path.join("build/debug/main.bin")).unwrap(),
        "main binary"
    );
    assert!(!feature_path.join("build/release").exists());
}

/// Same-named ignored files with different content are swapped (not clobbered)
#[rstest]
fn test_promote_swap_same_filename_different_content(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    let gitignore = "build/\n";
    commit_gitignore(&repo, repo.root_path(), gitignore);
    commit_gitignore(&repo, &feature_path, gitignore);

    // Both have build/output.bin with different content
    fs::create_dir_all(repo.root_path().join("build")).unwrap();
    fs::write(repo.root_path().join("build/output.bin"), "main output").unwrap();

    fs::create_dir_all(feature_path.join("build")).unwrap();
    fs::write(feature_path.join("build/output.bin"), "feature output").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Content should be swapped, not lost
    assert_eq!(
        fs::read_to_string(repo.root_path().join("build/output.bin")).unwrap(),
        "feature output",
        "main worktree should have feature's content"
    );
    assert_eq!(
        fs::read_to_string(feature_path.join("build/output.bin")).unwrap(),
        "main output",
        "feature worktree should have main's content"
    );
}

/// Promote and restore round-trip preserves gitignored files
#[rstest]
fn test_promote_swap_roundtrip(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    let gitignore = "build/\n*.log\n";
    commit_gitignore(&repo, repo.root_path(), gitignore);
    commit_gitignore(&repo, &feature_path, gitignore);

    // Create ignored files
    fs::create_dir_all(repo.root_path().join("build")).unwrap();
    fs::write(repo.root_path().join("build/artifact"), "main build").unwrap();
    fs::write(repo.root_path().join("app.log"), "main log").unwrap();

    fs::create_dir_all(feature_path.join("build")).unwrap();
    fs::write(feature_path.join("build/artifact"), "feature build").unwrap();
    fs::write(feature_path.join("debug.log"), "feature log").unwrap();

    // Promote feature → main
    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Restore: promote main back
    let output = repo
        .wt_command()
        .args(["step", "promote", "main"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // After round-trip: everything should be back to original state
    assert_eq!(branch_name(&repo, repo.root_path()), "main");
    assert_eq!(branch_name(&repo, &feature_path), "feature");

    assert_eq!(
        fs::read_to_string(repo.root_path().join("build/artifact")).unwrap(),
        "main build",
        "main worktree should have its original build artifact back"
    );
    assert_eq!(
        fs::read_to_string(repo.root_path().join("app.log")).unwrap(),
        "main log"
    );
    assert_eq!(
        fs::read_to_string(feature_path.join("build/artifact")).unwrap(),
        "feature build",
        "feature worktree should have its original build artifact back"
    );
    assert_eq!(
        fs::read_to_string(feature_path.join("debug.log")).unwrap(),
        "feature log"
    );
}

/// .worktreeinclude limits which ignored files are swapped
#[rstest]
fn test_promote_swap_respects_worktreeinclude(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // .worktreeinclude only includes build/ — .env and *.log should NOT be swapped
    let gitignore = "build/\n*.log\n.env\n";
    commit_gitignore(&repo, repo.root_path(), gitignore);
    commit_gitignore(&repo, &feature_path, gitignore);

    // Commit .worktreeinclude on both branches (must be tracked for clean worktree)
    fs::write(repo.root_path().join(".worktreeinclude"), "build/\n").unwrap();
    repo.run_git(&["add", ".worktreeinclude"]);
    repo.run_git(&["commit", "-m", "add worktreeinclude"]);

    fs::write(feature_path.join(".worktreeinclude"), "build/\n").unwrap();
    repo.run_git_in(&feature_path, &["add", ".worktreeinclude"]);
    repo.run_git_in(&feature_path, &["commit", "-m", "add worktreeinclude"]);

    // Main: build/ + .env + app.log
    fs::create_dir_all(repo.root_path().join("build")).unwrap();
    fs::write(repo.root_path().join("build/main-bin"), "main binary").unwrap();
    fs::write(repo.root_path().join(".env"), "MAIN_SECRET=1").unwrap();
    fs::write(repo.root_path().join("app.log"), "main log").unwrap();

    // Feature: build/ + .env + debug.log
    fs::create_dir_all(feature_path.join("build")).unwrap();
    fs::write(feature_path.join("build/feature-bin"), "feature binary").unwrap();
    fs::write(feature_path.join(".env"), "FEATURE_SECRET=1").unwrap();
    fs::write(feature_path.join("debug.log"), "feature log").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // build/ should be swapped (matches .worktreeinclude)
    assert_eq!(
        fs::read_to_string(repo.root_path().join("build/feature-bin")).unwrap(),
        "feature binary"
    );
    assert_eq!(
        fs::read_to_string(feature_path.join("build/main-bin")).unwrap(),
        "main binary"
    );

    // .env and *.log should NOT be swapped (excluded by .worktreeinclude)
    assert_eq!(
        fs::read_to_string(repo.root_path().join(".env")).unwrap(),
        "MAIN_SECRET=1",
        ".env should stay in place"
    );
    assert_eq!(
        fs::read_to_string(repo.root_path().join("app.log")).unwrap(),
        "main log",
        "app.log should stay in place"
    );
    assert_eq!(
        fs::read_to_string(feature_path.join(".env")).unwrap(),
        "FEATURE_SECRET=1",
        ".env should stay in place"
    );
    assert_eq!(
        fs::read_to_string(feature_path.join("debug.log")).unwrap(),
        "feature log",
        "debug.log should stay in place"
    );
}

/// Commit the same .gitignore and .worktreeinclude on main and in `feature`.
fn commit_ignore_and_include(repo: &TestRepo, feature_path: &Path, ignore: &str, include: &str) {
    for dir in [repo.root_path(), feature_path] {
        fs::write(dir.join(".gitignore"), ignore).unwrap();
        fs::write(dir.join(".worktreeinclude"), include).unwrap();
        repo.run_git_in(dir, &["add", ".gitignore", ".worktreeinclude"]);
        repo.run_git_in(dir, &["commit", "-m", "add ignore and include"]);
    }
}

/// An include pattern naming a path inside a wholly ignored directory swaps
/// that path and leaves its siblings. VCS state inside a built-in excluded
/// directory stays put even when a pattern names it.
#[rstest]
fn test_promote_swap_include_inside_ignored_directory(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    commit_ignore_and_include(
        &repo,
        &feature_path,
        ".cache/\n.jj/\n",
        ".cache/types/\n.jj/repo/\n",
    );
    for (dir, name) in [
        (repo.root_path(), "main"),
        (feature_path.as_path(), "feature"),
    ] {
        for sub in [".cache/types", ".cache/other", ".jj/repo"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
            fs::write(dir.join(sub).join("f"), name).unwrap();
        }
    }

    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let read = |dir: &Path, sub: &str| fs::read_to_string(dir.join(sub).join("f")).unwrap();
    assert_eq!(read(repo.root_path(), ".cache/types"), "feature");
    assert_eq!(read(&feature_path, ".cache/types"), "main");
    assert_eq!(read(repo.root_path(), ".cache/other"), "main");
    assert_eq!(read(repo.root_path(), ".jj/repo"), "main");
    assert_eq!(read(&feature_path, ".jj/repo"), "feature");
}

/// A destination reached through a symlinked directory outside the worktree
/// fails the promote and leaves the outside directory untouched.
#[cfg(unix)]
#[rstest]
fn test_promote_swap_refuses_destination_outside_worktree(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    commit_ignore_and_include(&repo, &feature_path, ".cache\n", ".cache/types/\n");
    fs::create_dir_all(repo.root_path().join(".cache/types")).unwrap();
    fs::write(repo.root_path().join(".cache/types/f"), "main").unwrap();
    let outside = repo.root_path().parent().unwrap().join("outside-cache");
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, feature_path.join(".cache")).unwrap();

    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("refusing to write outside destination worktree"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

/// When only one branch's `.worktreeinclude` selects a path, promote leaves the
/// other worktree's copy in place and keeps the staged one, overwriting neither.
#[rstest]
fn test_promote_swap_refuses_to_overwrite_unselected_file(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    commit_ignore_and_include(&repo, &feature_path, ".env\nconfig.local\n", ".env\n");
    repo.run_git(&["rm", "-q", ".worktreeinclude"]);
    repo.run_git(&["commit", "-m", "drop include"]);
    fs::write(repo.root_path().join("config.local"), "main").unwrap();
    fs::write(feature_path.join("config.local"), "feature").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("distributing config.local"), "{stderr}");
    assert_eq!(
        fs::read_to_string(feature_path.join("config.local")).unwrap(),
        "feature"
    );
    assert_eq!(
        fs::read_to_string(
            repo.root_path()
                .join(".git/wt/staging/promote/a/config.local")
        )
        .unwrap(),
        "main"
    );
}

/// An ignored file `.worktreeinclude` doesn't select stays in the worktree, so a
/// branch that tracks the same path is refused rather than checked out over it.
#[rstest]
fn test_promote_swap_refuses_tracked_file_over_unselected_file(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    commit_ignore_and_include(&repo, &feature_path, ".env\nconfig.local\n", ".env\n");
    fs::write(feature_path.join("config.local"), "tracked").unwrap();
    repo.run_git_in(&feature_path, &["add", "-f", "config.local"]);
    repo.run_git_in(&feature_path, &["commit", "-m", "track config"]);
    fs::write(repo.root_path().join("config.local"), "main").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("branch exchange failed at: switch main"),
        "{stderr}"
    );
    assert_eq!(
        fs::read_to_string(repo.root_path().join("config.local")).unwrap(),
        "main"
    );
}

/// No stale staging directory left after successful promote
#[rstest]
fn test_promote_swap_no_staging_leftover(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    let gitignore = "build/\n";
    commit_gitignore(&repo, repo.root_path(), gitignore);
    commit_gitignore(&repo, &feature_path, gitignore);

    fs::create_dir_all(repo.root_path().join("build")).unwrap();
    fs::write(repo.root_path().join("build/artifact"), "data").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The staging directory should be cleaned up
    let git_dir = repo.root_path().join(".git");
    assert!(
        !git_dir.join("wt/staging/promote").exists(),
        "staging directory should be cleaned up after promote"
    );
}

/// Tracked files are not affected by the swap
#[rstest]
fn test_promote_swap_does_not_touch_tracked_files(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    let gitignore = "build/\n";
    commit_gitignore(&repo, repo.root_path(), gitignore);
    commit_gitignore(&repo, &feature_path, gitignore);

    // Create a tracked file on main (committed, not ignored)
    fs::write(repo.root_path().join("src.txt"), "main source").unwrap();
    repo.run_git(&["add", "src.txt"]);
    repo.run_git(&["commit", "-m", "add source"]);

    // Create a tracked file on feature
    fs::write(feature_path.join("feat.txt"), "feature source").unwrap();
    repo.run_git_in(&feature_path, &["add", "feat.txt"]);
    repo.run_git_in(&feature_path, &["commit", "-m", "add feat source"]);

    // Create ignored files
    fs::create_dir_all(repo.root_path().join("build")).unwrap();
    fs::write(repo.root_path().join("build/main.o"), "main obj").unwrap();
    fs::create_dir_all(feature_path.join("build")).unwrap();
    fs::write(feature_path.join("build/feat.o"), "feat obj").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Tracked files should follow their branches (via git switch, not our swap)
    // Main worktree (now on feature) should have feat.txt from git switch
    assert_eq!(
        fs::read_to_string(repo.root_path().join("feat.txt")).unwrap(),
        "feature source"
    );
    // Feature worktree (now on main) should have src.txt from git switch
    assert_eq!(
        fs::read_to_string(feature_path.join("src.txt")).unwrap(),
        "main source"
    );

    // Ignored files should be swapped by our code
    assert_eq!(
        fs::read_to_string(repo.root_path().join("build/feat.o")).unwrap(),
        "feat obj"
    );
    assert_eq!(
        fs::read_to_string(feature_path.join("build/main.o")).unwrap(),
        "main obj"
    );
}

/// Hook action that interrupts wt as Ctrl-C does. The sleep keeps git running
/// until wt has received the signal, which `kill` doesn't wait for.
#[cfg(unix)]
const INTERRUPT_WT: &str = "{ kill -INT -$WT_PID; sleep 0.3; }";

/// Run `wt step promote feature` with a `post-checkout` hook that runs `action`
/// from the `checkouts`th checkout on. `$WT_PID` is wt's process group.
#[cfg(unix)]
fn promote_with_post_checkout(
    repo: &TestRepo,
    action: &str,
    checkouts: usize,
) -> std::process::Output {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;

    let count = repo.home_path().join("checkouts");
    let hook = repo.root_path().join(".git/hooks/post-checkout");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    let count_file = shell_escape::unix::escape(count.to_string_lossy());
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\necho x >> {count_file}\n[ $(wc -l < {count_file}) -lt {checkouts} ] || {action}\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    // `exec` keeps the shell's PID, so the hook can signal wt's process group,
    // as a terminal's Ctrl-C does.
    let mut cmd = std::process::Command::new("sh");
    repo.configure_wt_cmd(&mut cmd);
    cmd.args(["-c", r#"export WT_PID=$$; exec "$0" "$@""#])
        .arg(wt_bin())
        .args(["step", "promote", "feature"])
        .current_dir(repo.root_path())
        .process_group(0)
        .output()
        .unwrap()
}

/// A promote that fails or is interrupted partway puts both branches and the
/// ignored files back. The `post-checkout` hook runs after each `git switch`, so
/// it picks the step: `checkouts` is how many it sees before it acts. A hook that
/// fails goes on failing while the promote is undone; a git that has switched
/// already isn't a failure to undo.
#[rstest]
#[cfg(unix)]
#[case::fails_detaching("exit 1", 1, 5)]
#[case::fails_after_switching_main("exit 1", 3, 5)]
#[case::fails_after_switching_target("exit 1", 4, 5)]
#[case::interrupted_detaching(INTERRUPT_WT, 1, 130)]
#[case::interrupted_switching_main(INTERRUPT_WT, 3, 130)]
fn test_promote_stopped_partway_is_undone(
    mut repo: TestRepo,
    #[case] action: &str,
    #[case] checkouts: usize,
    #[case] exit_code: i32,
) {
    commit_gitignore(&repo, repo.root_path(), "local\n");
    let feature_path = repo.add_worktree("feature");
    repo.commit_in_worktree(&feature_path, "feature.txt", "feature", "Add feature");
    fs::write(repo.root_path().join("local"), "main data").unwrap();
    fs::write(feature_path.join("local"), "feature data").unwrap();
    let output = promote_with_post_checkout(&repo, action, checkouts);

    let stderr = String::from_utf8_lossy(&output.stderr);
    let code = crate::common::shell_exit_code(&output.status);
    assert_eq!(code, Some(exit_code), "{stderr}");
    assert!(
        stderr.contains("both worktrees are back as they were"),
        "{stderr}"
    );
    assert_eq!(branch_name(&repo, repo.root_path()), "main", "{stderr}");
    assert_eq!(branch_name(&repo, &feature_path), "feature", "{stderr}");
    let local = |path: &Path| fs::read_to_string(path.join("local")).unwrap();
    assert_eq!(local(repo.root_path()), "main data");
    assert_eq!(local(&feature_path), "feature data");
    for path in [repo.root_path(), &feature_path] {
        let status = repo.git_command().args(["status", "--porcelain"]);
        let status = status.current_dir(path).run().unwrap();
        assert!(status.stdout.is_empty(), "{stderr}");
    }
    assert!(!repo.root_path().join(".git/wt/staging/promote").exists());
}

/// Once the branches are exchanged, a signal waits for the ignored files too.
#[rstest]
#[cfg(unix)]
fn test_promote_interrupted_after_exchange_finishes(mut repo: TestRepo) {
    commit_gitignore(&repo, repo.root_path(), "local\n");
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join("local"), "main data").unwrap();

    let output = promote_with_post_checkout(&repo, INTERRUPT_WT, 4);

    let stderr = String::from_utf8_lossy(&output.stderr);
    let code = crate::common::shell_exit_code(&output.status);
    assert_eq!(code, Some(130), "{stderr}");
    assert!(stderr.contains("Promoted"), "{stderr}");
    assert_eq!(branch_name(&repo, repo.root_path()), "feature");
    assert_eq!(
        fs::read_to_string(feature_path.join("local")).unwrap(),
        "main data"
    );
}

/// What can't be put back is named, and doesn't keep the rest from going back.
#[rstest]
#[cfg(unix)]
#[case::failed("exit 1", 5)]
#[case::interrupted(INTERRUPT_WT, 130)]
fn test_promote_names_what_it_could_not_undo(
    mut repo: TestRepo,
    #[case] action: &str,
    #[case] exit_code: i32,
) {
    commit_gitignore(&repo, repo.root_path(), "*.local\n");
    repo.add_worktree("feature");
    fs::write(repo.root_path().join("a.local"), "main data").unwrap();
    fs::write(repo.root_path().join("b.local"), "main data").unwrap();

    // The hook leaves a file where one has to go back, and an untracked one.
    let action = format!("{{ echo hook > a.local; echo hook > left; {action}; }}");
    let output = promote_with_post_checkout(&repo, &action, 2);

    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    let code = crate::common::shell_exit_code(&output.status);
    assert_eq!(code, Some(exit_code), "{stderr}");
    assert!(
        stderr.contains("not everything could be undone"),
        "{stderr}"
    );
    assert!(stderr.contains("Ignored files are still in"), "{stderr}");
    assert!(stderr.contains("?? left"), "{stderr}");
    let read = |path: &str| fs::read_to_string(repo.root_path().join(path)).unwrap();
    assert_eq!(read(".git/wt/staging/promote/a/a.local"), "main data");
    assert_eq!(read("b.local"), "main data");
    assert_eq!(branch_name(&repo, repo.root_path()), "main");
}

/// Test that promote bails with guidance when stale staging directory exists
#[rstest]
fn test_promote_stale_staging_blocks_with_guidance(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let feature_path = repo.add_worktree("feature");

    // Ignored files present, as after a real interrupted promote. The leftover
    // check runs before any ignored-file discovery, so they are never staged.
    let gitignore = "build/\n";
    commit_gitignore(&repo, repo.root_path(), gitignore);
    commit_gitignore(&repo, &feature_path, gitignore);
    fs::create_dir_all(repo.root_path().join("build")).unwrap();
    fs::write(repo.root_path().join("build/artifact"), "main build").unwrap();

    // Create a fake leftover staging directory (as if previous promote was interrupted)
    let git_dir = repo.root_path().join(".git");
    let staging_dir = git_dir.join("wt/staging/promote");
    fs::create_dir_all(staging_dir.join("a")).unwrap();
    fs::write(staging_dir.join("a/leftover"), "leftover data").unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote", "feature"],
        None
    ));

    // Staging dir should still exist (not destroyed)
    assert!(staging_dir.exists(), "staging dir should be preserved");
    assert_eq!(
        fs::read_to_string(staging_dir.join("a/leftover")).unwrap(),
        "leftover data"
    );
}

/// Test error when linked worktree has detached HEAD (no-arg promote)
#[rstest]
fn test_promote_detached_head_linked(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let feature_path = repo.add_worktree("feature");

    // Detach HEAD in the linked worktree
    repo.detach_head_in_worktree("feature");

    // No-arg promote from linked worktree should fail due to detached HEAD
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["promote"],
        Some(&feature_path),
    ));
}

/// `step promote --format=json` reports `already_in_main` when target branch is
/// already in the main worktree, mirroring `step rebase --format=json` shape.
#[rstest]
fn test_promote_already_in_main_json(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let _feature_path = repo.add_worktree("feature");

    // 'main' is already in main worktree
    let output = repo
        .wt_command()
        .args(["step", "promote", "main", "--format=json"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON to stdout");
    assert_eq!(parsed["outcome"], "already_in_main");
    assert_eq!(parsed["branch"], "main");
}

/// `step promote --format=json` reports `promoted` with target, main_branch,
/// swapped count, and mismatch flag when a feature branch is promoted.
#[rstest]
fn test_promote_swap_json(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let _feature_path = repo.add_worktree_with_commit("feature", "f.txt", "x", "feat: x");

    let output = repo
        .wt_command()
        .args(["step", "promote", "feature", "--format=json"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "promote failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON to stdout");
    assert_eq!(parsed["outcome"], "promoted");
    assert_eq!(parsed["target"], "feature");
    assert_eq!(parsed["main_branch"], "main");
    assert_eq!(parsed["swapped"], 0);
    assert_eq!(parsed["mismatch"], true);

    // The mismatch warning still appears on stderr even in JSON mode (safety signal).
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("mismatched worktree state"),
        "expected mismatch warning on stderr, got: {stderr}"
    );
    // The "Promoted:" success line also goes to stderr in JSON mode, matching
    // `rebase`/`push`: the human status line is stderr, the JSON on stdout is
    // the machine-readable signal.
    assert!(
        stderr.contains("Promoted:"),
        "expected promote success line on stderr, got: {stderr}"
    );
}

/// `step promote --format=json` reports `mismatch: false` when restoring the
/// default branch back to the main worktree.
#[rstest]
fn test_promote_restore_json(mut repo: TestRepo) {
    let _settings_guard = setup_snapshot_settings(&repo).bind_to_scope();
    let feature_path = repo.add_worktree("feature");

    // First promote creates mismatch (main now has feature)
    repo.wt_command()
        .args(["step", "promote", "feature"])
        .output()
        .unwrap();

    // Now restore — promote the default branch (main) back
    let output = repo
        .wt_command()
        .args(["step", "promote", "main", "--format=json"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "restore failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON to stdout");
    assert_eq!(parsed["outcome"], "promoted");
    assert_eq!(parsed["target"], "main");
    assert_eq!(parsed["main_branch"], "feature");
    assert_eq!(parsed["swapped"], 0);
    assert_eq!(parsed["mismatch"], false);
}
