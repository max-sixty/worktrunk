use crate::common::{
    SLEEP_FOR_ABSENCE_CHECK, TestRepo, make_snapshot_cmd, merge_scenario,
    mock_commands::{create_mock_cargo, create_mock_llm_auth},
    prepend_path, repo, repo_with_alternate_primary, repo_with_multi_commit_feature,
    repo_with_remote, setup_snapshot_settings, wait_for_file, wait_for_file_content,
    wait_for_worktree_removed,
};
use ansi_str::AnsiStr;
use insta::assert_snapshot;
use insta_cmd::assert_cmd_snapshot;
use path_slash::PathExt as _;
use rstest::rstest;
use std::fs;
use std::path::{Path, PathBuf};

/// Snapshot `wt merge` with `env_vars` set and, when given, `mock_bin` first
/// on PATH as the mock playback's config dir.
fn snapshot_merge_with_env(
    test_name: &str,
    repo: &TestRepo,
    args: &[&str],
    cwd: Option<&Path>,
    mock_bin: Option<&Path>,
    env_vars: &[(&str, &str)],
) {
    let settings = setup_snapshot_settings(repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(repo, "merge", args, cwd);
        if let Some(mock_bin) = mock_bin {
            prepend_path(&mut cmd, mock_bin);
            cmd.env("WORKTRUNK_TEST_MOCK_CONFIG_DIR", mock_bin);
        }
        for (key, value) in env_vars {
            cmd.env(key, value);
        }
        assert_cmd_snapshot!(test_name, cmd);
    });
}

fn create_untracked_files_hidden_by_user_config(repo: &TestRepo, worktree: &Path) {
    repo.run_git(&["config", "status.showUntrackedFiles", "no"]);
    fs::create_dir(worktree.join("nested")).unwrap();
    fs::write(worktree.join("nested/first.txt"), "first").unwrap();
    fs::write(worktree.join("nested/second.txt"), "second").unwrap();

    let hidden = repo
        .git_command()
        .args(["status", "--porcelain"])
        .current_dir(worktree)
        .run()
        .unwrap();
    assert!(
        hidden.stdout.is_empty(),
        "the fixture must demonstrate that the user setting hides both files"
    );
}

fn assert_hidden_untracked_auto_staging_warning(output: &std::process::Output, command: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{command} should succeed; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("Auto-staging 1 untracked path:") && stderr.contains("nested/\n"),
        "the warning must name the hidden directory git add -A will stage; stderr:\n{stderr}"
    );
}

#[rstest]
fn test_merge_fast_forward(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;
    repo.run_git(&["config", "branch.feature.remote", "origin"]);
    repo.run_git(&["config", "branch.feature.merge", "refs/heads/feature"]);

    // Merge feature into main
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));

    // The deleted branch takes its config with it, as with `git branch -D`.
    let config = repo.git_output(&["config", "--local", "--list", "--name-only"]);
    assert!(!config.contains("branch.feature."), "{config}");
}

/// A diff between two revisions passes them as two arguments, and git checks
/// each against the filesystem, so a directory named like the target branch
/// must not make the merge's diffs ambiguous.
#[rstest]
fn test_merge_with_directory_named_like_target(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;
    fs::create_dir(feature_wt.join("main")).unwrap();

    let output = make_snapshot_cmd(&repo, "merge", &["main"], Some(&feature_wt))
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
}

///
/// When git runs a subcommand, it sets `GIT_EXEC_PATH` in the environment.
/// Shell integration cannot work in this case because cd directives cannot
/// propagate through git's subprocess to the parent shell.
#[rstest]
fn test_merge_as_git_subcommand(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;

    // Merge with GIT_EXEC_PATH set (simulating `git wt merge ...`)
    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(&repo, "merge", &["main"], Some(&feature_wt));
        crate::common::configure_git_subcommand(&mut cmd, &repo);
        cmd
    });
}

/// A `!wt` alias from the feature worktree exports `GIT_DIR` as that
/// worktree's private gitdir. `advance_target` then runs `read-tree -m -u`
/// with `current_dir` on main; if the child still sees the inherited
/// `GIT_DIR`, it writes feature's index and can leave main's worktree
/// unsynced (or dirty) while still reporting success.
#[rstest]
fn test_merge_syncs_target_when_git_dir_names_the_source(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;
    let git_dir = fs::read_to_string(feature_wt.join(".git")).unwrap();
    let git_dir = PathBuf::from(git_dir.trim().strip_prefix("gitdir: ").unwrap());

    let output = repo
        .wt_command()
        .current_dir(&feature_wt)
        .args(["merge", "main", "--no-remove", "--yes"])
        .env("GIT_DIR", &git_dir)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "wt merge must succeed when GIT_DIR names the source worktree.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        fs::read_to_string(repo.root_path().join("feature.txt")).unwrap_or_default(),
        "feature content",
        "the target worktree must receive the merged file",
    );
    let status = repo
        .git_command()
        .args(["status", "--porcelain"])
        .current_dir(repo.root_path())
        .run()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "the target worktree must be clean after the sync; got: {}",
        String::from_utf8_lossy(&status.stdout),
    );
}

#[rstest]
fn test_merge_primary_not_on_default_with_default_worktree(
    mut repo_with_alternate_primary: TestRepo,
) {
    let repo = &mut repo_with_alternate_primary;
    let feature_wt = repo.add_feature();

    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_with_no_remove_flag(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;

    // Merge with --no-remove flag (should not finish worktree)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--no-remove"],
        Some(&feature_wt)
    ));
}

/// `git worktree lock` is the user's explicit "don't remove this".
/// `wt remove` honors it; `wt merge` used to skip that guard and trash
/// the locked feature worktree after a successful merge.
#[rstest]
fn test_merge_preserves_locked_worktree(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;
    repo.lock_worktree("feature", Some("agent still running"));

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));

    assert!(
        feature_wt.exists(),
        "locked feature worktree must survive merge"
    );
}

/// Same preserve path as above, but `git worktree lock` with no reason.
#[rstest]
fn test_merge_preserves_locked_worktree_no_reason(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;
    repo.lock_worktree("feature", None);

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));

    assert!(
        feature_wt.exists(),
        "locked feature worktree must survive merge"
    );
}

/// Merging from a linked worktree that holds the default branch into another
/// branch: the default branch's worktree is never removed, so the merge
/// preserves it like the other blocking conditions instead of failing after
/// the merge already landed.
#[rstest]
fn test_merge_preserves_default_branch_worktree(mut repo_with_alternate_primary: TestRepo) {
    let repo = &mut repo_with_alternate_primary;
    let main_wt = repo.root_path().parent().unwrap().join("repo.main-wt");
    repo.commit_in_worktree(&main_wt, "main.txt", "main content", "Add main file");

    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["develop"],
        Some(&main_wt)
    ));

    assert!(
        main_wt.exists(),
        "the default branch's worktree must survive merge"
    );
}

#[rstest]
fn test_merge_already_on_target(repo: TestRepo) {
    // Already on main branch (repo root)
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "merge", &[], None));
}

/// When `worktrunk.default-branch` points at a branch that no longer
/// resolves locally (user deleted it externally), `wt merge` without
/// `--target` surfaces `StaleDefaultBranch` with cache-reset hints rather
/// than the generic `BranchNotFound` "create it?" path.
#[rstest]
fn test_merge_with_stale_default_branch_cache(mut repo: TestRepo) {
    // Configure a cached default branch that doesn't exist locally
    repo.run_git(&["config", "worktrunk.default-branch", "nonexistent"]);
    let feature_wt = repo.add_feature();
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "merge", &[], Some(&feature_wt)));
}

#[rstest]
fn test_merge_from_primary_worktree_to_other_branch(mut repo: TestRepo) {
    // Create a feature branch with a commit, then merge from main worktree into it.
    // Main worktree can't be removed, so should show "primary worktree" preservation.
    let feature_wt = repo.add_feature();
    drop(feature_wt); // we don't need the path; we'll run from main
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "merge", &["feature"], None));
}

#[rstest]
fn test_merge_dirty_working_tree(mut repo: TestRepo) {
    // Create a feature worktree with uncommitted changes
    let feature_wt = repo.add_worktree("feature");
    std::fs::write(feature_wt.join("dirty.txt"), "uncommitted content").unwrap();

    // Try to merge (should fail due to dirty working tree)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

/// The --no-commit flag skips the rebase step, so the push fails with not-fast-forward error.
/// The hint should say "Run 'wt merge' again" (not "Use 'wt merge'").
#[rstest]
fn test_merge_no_commit_not_fast_forward(repo: TestRepo) {
    // Get the initial commit SHA to create feature branch from there
    let initial_sha = String::from_utf8_lossy(
        &repo
            .git_command()
            .args(["rev-parse", "HEAD"])
            .run()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string();

    // Add commit to main (this advances main beyond the initial commit)
    std::fs::write(repo.root_path().join("main.txt"), "main content").unwrap();
    repo.run_git(&["add", "main.txt"]);
    repo.run_git(&["commit", "-m", "Add main file"]);

    // Create feature worktree from the INITIAL commit (before main advanced)
    let feature_path = repo.root_path().parent().unwrap().join("feature");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        feature_path.to_str().unwrap(),
        &initial_sha,
    ]);

    // Add a commit on feature branch
    std::fs::write(feature_path.join("feature.txt"), "feature content").unwrap();
    repo.run_git_in(&feature_path, &["add", "feature.txt"]);
    repo.run_git_in(&feature_path, &["commit", "-m", "Add feature file"]);

    // Try to merge with --no-commit --no-remove (skips rebase, so push fails with not-fast-forward)
    // Main has "Add main file" commit that feature doesn't have as ancestor
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--no-commit", "--no-remove"],
        Some(&feature_path)
    ));
}

#[rstest]
fn test_merge_rebase_conflict(repo: TestRepo) {
    // Create a shared file
    std::fs::write(repo.root_path().join("shared.txt"), "initial content\n").unwrap();
    repo.run_git(&["add", "shared.txt"]);
    repo.commit("Add shared file");

    // Modify shared.txt in main branch (from the base commit)
    std::fs::write(repo.root_path().join("shared.txt"), "main version\n").unwrap();
    repo.run_git(&["add", "shared.txt"]);
    repo.run_git(&["commit", "-m", "Update shared.txt in main"]);

    // Create a feature worktree branching from before the main commit
    // We need to create it from the original commit, not current main
    let base_commit = String::from_utf8_lossy(
        &repo
            .git_command()
            .args(["rev-parse", "HEAD~1"])
            .run()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string();

    let feature_wt = repo.root_path().parent().unwrap().join("repo.feature");
    repo.run_git(&[
        "worktree",
        "add",
        feature_wt.to_str().unwrap(),
        "-b",
        "feature",
        &base_commit,
    ]);

    // Modify the same file with conflicting content
    std::fs::write(feature_wt.join("shared.txt"), "feature version\n").unwrap();
    repo.run_git_in(&feature_wt, &["add", "shared.txt"]);
    repo.run_git_in(
        &feature_wt,
        &["commit", "-m", "Update shared.txt in feature"],
    );

    // Try to merge - should fail with rebase conflict
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_to_default_branch(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;

    // Merge without specifying target (should use default branch)
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "merge", &[], Some(&feature_wt)));
}

#[rstest]
fn test_merge_with_caret_symbol(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;

    // Merge using ^ symbol (should resolve to default branch)
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "merge", &["^"], Some(&feature_wt)));
}

#[rstest]
fn test_merge_error_detached_head(repo: TestRepo) {
    // Detach HEAD in the repo
    repo.detach_head();

    // Try to merge (should fail - detached HEAD)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main"],
        Some(repo.root_path())
    ));
}

#[rstest]
fn test_merge_squash_deterministic(mut repo: TestRepo) {
    let repo = &mut repo;
    // Create a feature worktree and make multiple commits
    let feature_wt = repo.add_worktree("feature");
    repo.commit_in_worktree(&feature_wt, "file1.txt", "content 1", "feat: add file 1");
    repo.commit_in_worktree(&feature_wt, "file2.txt", "content 2", "fix: update logic");
    repo.commit_in_worktree(&feature_wt, "file3.txt", "content 3", "docs: update readme");

    // Merge (squashing is now the default - no LLM configured, should use deterministic message)
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_squash_with_llm(mut repo: TestRepo) {
    let repo = &mut repo;
    // Create a feature worktree and make multiple commits
    let feature_wt = repo.add_worktree("feature");
    repo.commit_in_worktree(
        &feature_wt,
        "auth.txt",
        "auth module",
        "feat: add authentication",
    );
    repo.commit_in_worktree(
        &feature_wt,
        "auth.txt",
        "auth module updated",
        "fix: handle edge case",
    );

    // Configure mock LLM command via config file
    // Use sh -c to consume stdin and return a fixed message
    let worktrunk_config = r#"
[commit.generation]
command = "cat >/dev/null && echo 'feat: implement user authentication system'"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    // (squashing is now the default, no need for --squash flag)
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_squash_llm_command_not_found(mut repo: TestRepo) {
    let repo = &mut repo;
    // Create a feature worktree and make multiple commits
    let feature_wt = repo.add_worktree("feature");
    repo.commit_in_worktree(&feature_wt, "file1.txt", "content 1", "feat: new feature");
    repo.commit_in_worktree(&feature_wt, "file2.txt", "content 2", "fix: bug fix");

    // Configure LLM command that doesn't exist - should error
    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(repo, "merge", &["main"], Some(&feature_wt));
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "nonexistent-llm-command",
        );
        cmd
    });
}

#[rstest]
fn test_merge_squash_llm_error(mut repo: TestRepo) {
    let repo = &mut repo;
    // Test that LLM command errors show proper gutter formatting with full command

    // Create a feature worktree and make commits
    let feature_wt = repo.add_worktree("feature");
    repo.commit_in_worktree(&feature_wt, "file1.txt", "content 1", "feat: new feature");
    repo.commit_in_worktree(&feature_wt, "file2.txt", "content 2", "fix: bug fix");

    // Configure LLM command via config file with command that will fail
    // This tests that:
    // 1. The full command is shown in the error header
    // 2. The error output appears in a gutter
    // Note: We consume stdin first to avoid race condition where stdin write fails
    // before stderr is captured (broken pipe if process exits before reading stdin)
    let worktrunk_config = r#"
[commit.generation]
command = "cat > /dev/null; echo 'Error: connection refused' >&2 && exit 1"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_squash_single_commit(mut repo: TestRepo) {
    let repo = &mut repo;
    // Create a feature worktree with only one commit
    let feature_wt =
        repo.add_worktree_with_commit("feature", "file1.txt", "content", "feat: single commit");

    // Merge (squashing is default) - should skip squashing since there's only one commit
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_no_squash(repo_with_multi_commit_feature: TestRepo) {
    let repo = &repo_with_multi_commit_feature;
    let feature_wt = &repo.worktrees["feature"];

    // Merge with --no-squash - should NOT squash the commits
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main", "--no-squash"],
        Some(feature_wt)
    ));
}

#[rstest]
fn test_merge_squash_empty_changes(mut repo: TestRepo) {
    let repo = &mut repo;
    // Create a feature worktree with commits that result in no net changes
    let feature_wt = repo.add_worktree("feature");

    // Get the initial content of file.txt (created by the initial commit)
    let file_path = feature_wt.join("file.txt");
    let initial_content = std::fs::read_to_string(&file_path).unwrap();

    // Commit 1: Modify file.txt
    repo.commit_in_worktree(&feature_wt, "file.txt", "change1", "Change 1");

    // Commit 2: Modify file.txt again
    repo.commit_in_worktree(&feature_wt, "file.txt", "change2", "Change 2");

    // Commit 3: Revert to original content
    repo.commit_in_worktree(
        &feature_wt,
        "file.txt",
        &initial_content,
        "Revert to initial",
    );

    // Merge (squashing is default) - should succeed even when commits result in no net changes
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_auto_commit_deterministic(mut repo: TestRepo) {
    let repo = &mut repo;
    // Create a feature worktree with a commit
    let feature_wt = repo.add_worktree_with_commit(
        "feature",
        "feature.txt",
        "initial content",
        "feat: initial feature",
    );

    // Now add uncommitted tracked changes
    std::fs::write(feature_wt.join("feature.txt"), "modified content").unwrap();

    // Merge - should auto-commit with deterministic message (no LLM configured)
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

/// `--stage=none` and `--stage=tracked` exclude untracked files from the
/// auto-commit. An untracked-only worktree therefore has nothing to commit,
/// but the existing feature commits should still merge while the file stays
/// in the preserved source worktree.
#[rstest]
fn test_merge_ignores_untracked_only_changes_outside_stage_scope(
    mut repo: TestRepo,
    #[values("none", "tracked")] stage: &str,
) {
    let repo = &mut repo;
    let feature_wt =
        repo.add_worktree_with_commit("feature", "feature.txt", "feature", "Add feature");
    fs::create_dir_all(feature_wt.join(".config")).unwrap();
    repo.commit_in_worktree(
        &feature_wt,
        ".config/wt.toml",
        r#"pre-commit = "touch pre-commit-ran""#,
        "Add pre-commit hook",
    );
    let feature_tip = repo.git_output(&["rev-parse", "feature"]);
    fs::write(feature_wt.join("untracked.txt"), "scratch").unwrap();

    let output = repo
        .wt_command()
        .args([
            "merge",
            "main",
            &format!("--stage={stage}"),
            "--no-squash",
            "--no-remove",
            "--yes",
        ])
        .current_dir(&feature_wt)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "merge with --stage={stage} should skip the empty auto-commit: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(repo.git_output(&["rev-parse", "main"]), feature_tip);
    assert_eq!(
        repo.git_output(&["rev-parse", "feature"]),
        feature_tip,
        "skipping the auto-commit must not add a commit to the feature branch"
    );
    assert!(
        feature_wt.join("untracked.txt").exists(),
        "the untracked file must remain in the preserved source worktree"
    );
    assert!(
        !feature_wt.join("pre-commit-ran").exists(),
        "pre-commit must not run when the stage mode leaves nothing to commit"
    );
}

#[rstest]
fn test_merge_auto_commit_with_llm(mut repo: TestRepo) {
    let repo = &mut repo;
    // Create a feature worktree with a commit
    let feature_wt = repo.add_worktree_with_commit(
        "feature",
        "auth.txt",
        "initial auth",
        "feat: add authentication",
    );

    // Now add uncommitted tracked changes
    std::fs::write(feature_wt.join("auth.txt"), "improved auth with validation").unwrap();

    // Configure mock LLM command via config file
    // Use sh -c to consume stdin and return a fixed message (must consume stdin for cross-platform compatibility)
    let worktrunk_config = r#"
[commit.generation]
command = "cat >/dev/null && echo 'fix: improve auth validation logic'"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    // Merge with LLM configured - should auto-commit with LLM commit message
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_auto_commit_and_squash(repo_with_multi_commit_feature: TestRepo) {
    let repo = &repo_with_multi_commit_feature;
    let feature_wt = &repo.worktrees["feature"];

    // Add uncommitted tracked changes
    std::fs::write(feature_wt.join("file1.txt"), "updated content 1").unwrap();

    // Configure mock LLM command via config file
    // Use sh -c to consume stdin and return a fixed message (must consume stdin for cross-platform compatibility)
    let worktrunk_config = r#"
[commit.generation]
command = "cat >/dev/null && echo 'fix: update file 1 content'"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    // Merge (squashing is default) - should stage uncommitted changes, then squash all commits including the staged changes
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main"],
        Some(feature_wt)
    ));
}

#[rstest]
fn test_merge_with_untracked_files(mut repo: TestRepo) {
    let repo = &mut repo;
    // Create a feature worktree with one commit
    let feature_wt =
        repo.add_worktree_with_commit("feature", "file1.txt", "content 1", "feat: add file 1");

    // Add untracked files
    std::fs::write(feature_wt.join("untracked1.txt"), "untracked content 1").unwrap();
    std::fs::write(feature_wt.join("untracked2.txt"), "untracked content 2").unwrap();

    // Merge - should show warning about untracked files
    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(repo, "merge", &["main"], Some(&feature_wt));
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'fix: commit changes'",
        );
        cmd
    });
}

#[rstest]
fn test_merge_pre_merge_command_success(mut repo: TestRepo) {
    // Create project config with pre-merge command
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("wt.toml"), r#"pre-merge = "exit 0""#).unwrap();

    repo.commit("Add config");

    let feature_wt = repo.add_feature();

    // Merge with --yes to skip approval prompts
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--yes"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_pre_merge_command_failure(mut repo: TestRepo) {
    // Create project config with failing pre-merge command
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("wt.toml"), r#"pre-merge = "exit 1""#).unwrap();

    repo.commit("Add config");

    let feature_wt = repo.add_feature();

    // Merge with --yes - pre-merge command should fail and block merge
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--yes"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_pre_merge_command_no_hooks(mut repo: TestRepo) {
    // Create project config with failing pre-merge command
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("wt.toml"), r#"pre-merge = "exit 1""#).unwrap();

    repo.commit("Add config");

    let feature_wt = repo.add_feature();

    // Merge with --no-hooks - should skip pre-merge commands and succeed
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--no-hooks"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_pre_merge_command_named(mut repo: TestRepo) {
    // Create project config with named pre-merge commands
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        r#"
pre-merge = [
    {format = "exit 0"},
    {lint = "exit 0"},
    {test = "exit 0"},
]
"#,
    )
    .unwrap();

    repo.commit("Add config");

    let feature_wt = repo.add_feature();

    // Merge with --yes - all pre-merge commands should pass
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--yes"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_post_merge_command_success(mut repo: TestRepo) {
    // Create project config with post-merge command that writes a marker file
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        r#"post-merge = "echo 'merged {{ branch }} to {{ target }}' > post-merge-ran.txt""#,
    )
    .unwrap();

    repo.commit("Add config");

    let feature_wt = repo.add_feature();

    // Merge with --yes
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--yes"],
        Some(&feature_wt)
    ));

    // Verify the command ran in the main worktree (not the feature worktree).
    // post-merge runs in the background, so poll for the file.
    let marker_file = repo.root_path().join("post-merge-ran.txt");
    wait_for_file_content(&marker_file);
    let content = fs::read_to_string(&marker_file).unwrap();
    assert!(
        content.contains("merged feature to main"),
        "Marker file should contain correct branch and target: {}",
        content
    );
}

#[rstest]
fn test_merge_post_merge_command_skipped_with_no_hooks(mut repo: TestRepo) {
    // Create project config with post-merge command that writes a marker file
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        r#"post-merge = "echo 'merged {{ branch }} to {{ target }}' > post-merge-ran.txt""#,
    )
    .unwrap();

    repo.commit("Add config");

    let feature_wt = repo.add_feature();

    // Merge with --no-hooks - hook should be skipped entirely
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--yes", "--no-hooks"],
        Some(&feature_wt)
    ));

    // Verify the command did not run in the main worktree
    let marker_file = repo.root_path().join("post-merge-ran.txt");
    assert!(
        !marker_file.exists(),
        "Post-merge command should not run when --no-hooks is set"
    );
}

#[rstest]
fn test_merge_no_verify_deprecated_still_works(mut repo: TestRepo) {
    let feature_wt = repo.add_feature();

    // --no-verify should still work but emit a deprecation warning
    let output = repo
        .wt_command()
        .args(["merge", "main", "--yes", "--no-verify"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--no-verify is deprecated"),
        "Expected deprecation warning in stderr: {stderr}"
    );
    assert!(
        stderr.contains("--no-hooks"),
        "Expected --no-hooks suggestion in stderr: {stderr}"
    );
}

#[rstest]
fn test_merge_post_merge_command_failure(mut repo: TestRepo) {
    // Create project config with failing post-merge command
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("wt.toml"), r#"post-merge = "exit 1""#).unwrap();

    repo.commit("Add config");

    let feature_wt = repo.add_feature();

    // Merge with --yes - post-merge command should fail but merge should complete.
    // Set PWD to repo root so CWD recovery consistently finds the test repo
    // (without this, $PWD is inherited from the test runner and recovery may
    // find a different repo in CI).
    let mut cmd = make_snapshot_cmd(&repo, "merge", &["main", "--yes"], Some(&feature_wt));
    cmd.env("PWD", repo.root_path());
    assert_cmd_snapshot!(cmd);
}

/// When the CWD is removed but the default branch can't be resolved,
/// the hint should suggest `wt list` instead of `wt switch ^`.
#[rstest]
fn test_merge_cwd_removed_hint_fallback_to_list(mut repo: TestRepo) {
    // Create project config with failing post-merge command
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("wt.toml"), r#"post-merge = "exit 1""#).unwrap();

    repo.commit("Add config");

    // Set default branch to a nonexistent branch so `wt switch ^` won't resolve
    repo.run_git(&["config", "worktrunk.default-branch", "nonexistent"]);

    let feature_wt = repo.add_feature();

    // Set PWD to repo root so recovery finds the test repo after CWD deletion.
    // (Without this, $PWD is inherited from the test runner and recovery finds
    // the dev repo instead.)
    let mut cmd = make_snapshot_cmd(&repo, "merge", &["main", "--yes"], Some(&feature_wt));
    cmd.env("PWD", repo.root_path());
    assert_cmd_snapshot!(cmd);
}

/// When the CWD is removed and recovery can't find any repo,
/// the hint should show just the message with no command suggestion.
///
/// Windows-only skip: on Windows, `current_dir()` succeeds even after
/// directory deletion (process handle keeps it alive), so `Repository::current()`
/// works and the hint correctly suggests `wt switch ^` instead.
#[cfg(not(target_os = "windows"))]
#[rstest]
fn test_merge_cwd_removed_hint_no_recovery(mut repo: TestRepo) {
    // Create project config with failing post-merge command
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("wt.toml"), r#"post-merge = "exit 1""#).unwrap();

    repo.commit("Add config");

    let feature_wt = repo.add_feature();

    // Set PWD to the feature worktree. After merge removes it, recovery walks up
    // from the deleted path but can't associate it with the repo (worktree was
    // properly cleaned up), so recovery fails.
    let mut cmd = make_snapshot_cmd(&repo, "merge", &["main", "--yes"], Some(&feature_wt));
    cmd.env("PWD", &feature_wt);
    assert_cmd_snapshot!(cmd);
}

/// A merge that removes the worktree the caller is standing in must name the
/// destination it could not cd to.
///
/// Without shell integration the caller is left in a deleted directory, and
/// unless a post-merge hook announcement names the destination, no other line
/// of the merge output prints a path to move to — `wt switch ^` does not
/// recover from wt's own clean removal, because the removal prunes the admin
/// entry that deleted-CWD recovery matches on. The warning is what un-strands
/// the caller.
#[rstest]
fn test_merge_cwd_removed_warning_names_destination(mut repo: TestRepo) {
    let feature_wt = repo.add_feature();

    let output = repo
        .wt_command()
        .args(["merge", "main", "--yes", "--no-hooks"])
        .current_dir(&feature_wt)
        .env("PWD", &feature_wt)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "merge should succeed; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    let plain = stderr.ansi_strip();
    let warning = plain
        .lines()
        .find(|line| line.contains("hange directory"))
        .unwrap_or_else(|| panic!("merge should warn that it cannot cd; stderr:\n{stderr}"));
    // `format_path_for_display` renders the destination home-relative, so match
    // on the primary worktree's directory name rather than the tempdir prefix.
    let named = warning
        .split_once(" @ ")
        .and_then(|(_, rest)| rest.split_once(", but "))
        .map(|(path, _)| path);
    let root_name = repo.root_path().file_name().unwrap().to_string_lossy();
    assert!(
        named.is_some_and(|path| path.ends_with(&*root_name)),
        "the warning must name the destination worktree, since the removal deleted the caller's cwd; stderr:\n{stderr}"
    );
}

#[rstest]
fn test_merge_post_merge_command_named(mut repo: TestRepo) {
    // Create project config with named post-merge commands
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        r#"
[post-merge]
notify = "echo 'Merge to {{ target }} complete' > notify.txt"
deploy = "echo 'Deploying branch {{ branch }}' > deploy.txt"
"#,
    )
    .unwrap();

    repo.commit("Add config");

    let feature_wt = repo.add_feature();

    // Merge with --yes
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--yes"],
        Some(&feature_wt)
    ));

    // Verify both commands ran (poll for background pipeline runner completion)
    let notify_file = repo.root_path().join("notify.txt");
    let deploy_file = repo.root_path().join("deploy.txt");
    wait_for_file(&notify_file);
    wait_for_file(&deploy_file);
}

#[rstest]
fn test_merge_post_merge_runs_with_nothing_to_merge(mut repo: TestRepo) {
    // Verify post-merge hooks run even when there's nothing to merge

    // Create project config with post-merge command
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        r#"post-merge = "echo 'post-merge ran' > post-merge-ran.txt""#,
    )
    .unwrap();

    repo.commit("Add config");

    // Create a worktree for main (destination for post-merge commands)

    // Create a feature worktree with NO commits (already up-to-date with main)
    let feature_wt = repo.add_worktree("feature");

    // Merge with --yes - nothing to merge but post-merge should still run
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--yes"],
        Some(&feature_wt)
    ));

    // Verify the post-merge command ran in the main worktree.
    // post-merge runs in the background, so poll for the file.
    let marker_file = repo.root_path().join("post-merge-ran.txt");
    wait_for_file(&marker_file);
}

#[rstest]
fn test_merge_post_merge_runs_in_destination_with_no_remove(mut repo: TestRepo) {
    // `--no-remove` keeps the feature worktree, but `post-merge` is anchored on
    // the merge destination either way: the hook's cwd is the target worktree,
    // not the preserved feature worktree its `worktree_path` names.
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        r#"post-merge = "echo ran > post-merge-cwd.txt""#,
    )
    .unwrap();
    repo.commit("Add config");

    let feature_wt = repo.add_worktree("feature");
    fs::write(feature_wt.join("feature.txt"), "feature content").unwrap();

    let output = repo
        .wt_command()
        .args(["merge", "main", "--no-remove", "--yes"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "merge failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The hook wrote its marker relative to its cwd: the destination worktree.
    wait_for_file(&repo.root_path().join("post-merge-cwd.txt"));
    let feature_marker = feature_wt.join("post-merge-cwd.txt");
    assert!(
        !feature_marker.exists(),
        "post-merge ran in the preserved feature worktree: {}",
        feature_marker.display()
    );
}

#[rstest]
fn test_merge_post_merge_runs_from_main_branch(repo: TestRepo) {
    // Verify post-merge hooks run when merging from main to main (nothing to do)

    // Create project config with post-merge command
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        r#"post-merge = "echo 'post-merge ran from main' > post-merge-ran.txt""#,
    )
    .unwrap();

    repo.commit("Add config");

    // Run merge from main branch (repo root) - nothing to merge
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "merge", &["--yes"], None));

    // Verify the post-merge command ran.
    // post-merge runs in the background, so poll for the file.
    let marker_file = repo.root_path().join("post-merge-ran.txt");
    wait_for_file(&marker_file);
}

#[rstest]
fn test_merge_pre_commit_command_success(mut repo: TestRepo) {
    // Create project config with pre-commit command
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        r#"pre-commit = "echo 'Pre-commit check passed'""#,
    )
    .unwrap();

    repo.commit("Add config");

    // Create a feature worktree and make a change
    let feature_wt = repo.add_worktree("feature");
    fs::write(feature_wt.join("feature.txt"), "feature content").unwrap();

    // Merge with --yes (changes uncommitted, should trigger pre-commit hook)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--yes"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_pre_commit_command_failure(mut repo: TestRepo) {
    // Create project config with failing pre-commit command
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("wt.toml"), r#"pre-commit = "exit 1""#).unwrap();

    repo.commit("Add config");

    // Create a feature worktree and make a change
    let feature_wt = repo.add_worktree("feature");
    fs::write(feature_wt.join("feature.txt"), "feature content").unwrap();

    // Merge with --yes - pre-commit command should fail and block merge
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--yes"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_pre_squash_command_success(mut repo: TestRepo) {
    // Create project config with pre-commit command (used for both squash and no-squash)
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        "pre-commit = \"echo 'Pre-commit check passed'\"",
    )
    .unwrap();

    repo.commit("Add config");

    // Create a feature worktree and make commits
    let feature_wt = repo.add_feature();

    // Merge with --yes (squashing is now the default)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--yes"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_pre_squash_command_failure(mut repo: TestRepo) {
    // Create project config with failing pre-commit command (used for both squash and no-squash)
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("wt.toml"), r#"pre-commit = "exit 1""#).unwrap();

    repo.commit("Add config");

    let feature_wt = repo.add_feature();

    // Merge with --yes (squashing is default) - pre-commit command should fail and block merge
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--yes"],
        Some(&feature_wt)
    ));
}

/// Bug #3: Pre-commit hooks should be collected for approval when squashing,
/// even if the worktree is clean (no uncommitted changes).
///
/// Scenario: Feature worktree has multiple commits to squash, but no dirty files.
/// Without the fix, pre-commit hooks would run during squash without approval.
/// With the fix, pre-commit hooks are collected upfront and approved.
#[rstest]
fn test_merge_pre_commit_collected_for_squash_clean_worktree(
    repo_with_multi_commit_feature: TestRepo,
) {
    let repo = &repo_with_multi_commit_feature;
    let feature_wt = repo.worktrees["feature"].clone();

    // Create project config in the FEATURE worktree (where merge runs)
    // This ensures the config is visible when loading project config
    let config_dir = feature_wt.join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        "pre-commit = \"echo 'Pre-commit from squash'\"",
    )
    .unwrap();
    // Commit the config in the feature worktree
    repo.run_git_in(&feature_wt, &["add", ".config/wt.toml"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Add config"]);

    // Feature worktree is CLEAN (no uncommitted changes) but has 3 commits to squash.
    // Pre-commit should be collected and approved before squash runs.
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main", "--yes"],
        Some(&feature_wt)
    ));
}

/// A pre-commit hook's edits land in the squash commit, as they do in the
/// commit `wt step commit` makes: Worktrunk stages again after the hook runs.
#[rstest]
fn test_step_squash_includes_pre_commit_hook_edits(repo_with_multi_commit_feature: TestRepo) {
    let repo = &repo_with_multi_commit_feature;
    let feature_wt = repo.worktrees["feature"].clone();

    let config_dir = feature_wt.join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        "pre-commit = \"echo formatted > fmt.txt\"",
    )
    .unwrap();
    repo.run_git_in(&feature_wt, &["add", ".config/wt.toml"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Add config"]);

    let output = repo
        .wt_command()
        .args(["step", "squash", "--yes"])
        .current_dir(&feature_wt)
        .env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'feat: combined'",
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "step squash failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        repo.git_output(&["rev-parse", "feature^"]),
        repo.git_output(&["rev-parse", "main"])
    );
    assert_eq!(repo.git_output(&["show", "feature:fmt.txt"]), "formatted");
    assert_eq!(
        repo.git_output(&["-C", feature_wt.to_str().unwrap(), "status", "--porcelain"]),
        ""
    );
}

/// A pre-commit hook that reads the index (`pre-commit run`, lint-staged,
/// `git diff --cached`) sees the uncommitted changes Worktrunk is about to
/// commit, so a gate on them blocks the commit. `merge` covers the squash path
/// and `step commit` the plain commit path.
#[rstest]
#[case::merge(&["merge", "main", "--yes"])]
#[case::step_commit(&["step", "commit", "--yes"])]
fn test_pre_commit_hook_sees_staged_changes(
    repo_with_multi_commit_feature: TestRepo,
    #[case] args: &[&str],
) {
    let repo = &repo_with_multi_commit_feature;
    let feature_wt = repo.worktrees["feature"].clone();

    let config_dir = feature_wt.join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        "pre-commit = \"! git diff --cached | grep -q FORBIDDEN\"",
    )
    .unwrap();
    repo.run_git_in(&feature_wt, &["add", ".config/wt.toml"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Add config"]);
    let feature_head = repo.git_output(&["rev-parse", "feature"]);
    let main_head = repo.git_output(&["rev-parse", "main"]);

    fs::write(feature_wt.join("new.txt"), "FORBIDDEN\n").unwrap();

    let output = repo
        .wt_command()
        .args(args)
        .current_dir(&feature_wt)
        .env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'feat: combined'",
        )
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "pre-commit gate passed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(repo.git_output(&["rev-parse", "feature"]), feature_head);
    assert_eq!(repo.git_output(&["rev-parse", "main"]), main_head);
}

/// With no pre-commit hook configured, a commit stages once. The second
/// staging pass only picks up edits a hook made, so running it with no hook
/// would repeat a full `git status` and `git add` for nothing.
#[rstest]
#[case::merge(&["-vv", "merge", "main", "--yes"])]
#[case::step_commit(&["-vv", "step", "commit", "--yes"])]
fn test_commit_stages_once_without_pre_commit_hook(
    repo_with_multi_commit_feature: TestRepo,
    #[case] args: &[&str],
) {
    let repo = &repo_with_multi_commit_feature;
    let feature_wt = repo.worktrees["feature"].clone();
    fs::write(feature_wt.join("new.txt"), "content\n").unwrap();

    let output = repo
        .wt_command()
        .args(args)
        .current_dir(&feature_wt)
        .env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'feat: combined'",
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "commit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let trace_log =
        crate::common::resolve_git_common_dir(repo.root_path()).join("wt/logs/trace.log");
    let trace = fs::read_to_string(&trace_log).unwrap();
    let untracked_scans = trace
        .lines()
        .filter(|line| line.contains("$ git status --porcelain -z -unormal"))
        .count();
    assert_eq!(untracked_scans, 1, "trace.log: {trace}");
}

// README EXAMPLE GENERATION TESTS
// These tests are specifically designed to generate realistic output examples for the README.
// The snapshots from these tests are manually copied into README.md to show users what
// worktrunk output looks like in practice.

/// Generate README example: Simple merge workflow with a single commit
/// This demonstrates the basic "What It Does" flow - create worktree, make changes, merge back.
///
/// Output is used in README.md "What It Does" section.
/// Merge output: tests/snapshots/integration__integration_tests__merge__readme_example_simple.snap
/// Switch output: tests/snapshots/integration__integration_tests__merge__readme_example_simple_switch.snap
///
#[rstest]
fn test_readme_example_simple(repo: TestRepo) {
    // Snapshot the switch --create command (runs from bare repo)
    assert_cmd_snapshot!(
        "readme_example_simple_switch",
        make_snapshot_cmd(&repo, "switch", &["--create", "fix-auth"], None)
    );

    // Get the created worktree path and make a commit
    let feature_wt = repo.root_path().parent().unwrap().join("repo.fix-auth");
    let auth_rs = r#"// JWT validation utilities
pub struct JwtClaims {
    pub sub: String,
    pub scope: String,
}

pub fn validate(token: &str) -> bool {
    token.starts_with("Bearer ") && token.split('.').count() == 3
}

pub fn refresh(refresh_token: &str) -> String {
    format!("{}::refreshed", refresh_token)
}
"#;
    std::fs::write(feature_wt.join("auth.rs"), auth_rs).unwrap();

    repo.run_git_in(&feature_wt, &["add", "auth.rs"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Implement JWT validation"]);

    // Snapshot the merge command
    assert_cmd_snapshot!(
        "readme_example_simple",
        make_snapshot_cmd(&repo, "merge", &["main"], Some(&feature_wt))
    );
}

/// Generate README example: Complex merge with multiple hooks
/// This demonstrates advanced features - pre-merge hooks (tests, lints), post-merge hooks.
/// Shows the full power of worktrunk's automation capabilities.
///
/// Output is used in README.md "Advanced Features" or "Project Automation" section.
/// Source: tests/snapshots/integration__integration_tests__merge__readme_example_complex.snap
#[rstest]
fn test_readme_example_complex(mut repo: TestRepo) {
    // Create project config with multiple hooks
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();

    // Create mock commands for realistic output (cross-platform)
    let bin_dir = repo.root_path().join(".bin");
    fs::create_dir_all(&bin_dir).unwrap();

    // Create cross-platform mock commands
    create_mock_cargo(&bin_dir);
    create_mock_llm_auth(&bin_dir);

    let config_content = r#"
pre-merge = [
    {"test" = "cargo test"},
    {"lint" = "cargo clippy"},
]

[post-merge]
"install" = "cargo install --path ."
"#;

    fs::write(config_dir.join("wt.toml"), config_content).unwrap();

    // Commit the config and mock cargo
    repo.run_git(&["add", ".config/wt.toml", ".bin"]);
    repo.run_git(&["commit", "-m", "Add project automation config"]);

    // Create a feature worktree and make multiple commits
    let feature_wt = repo.add_worktree("feature-auth");

    // First commit: token refresh
    let commit_one = r#"// Token refresh logic
pub fn refresh(secret: &str, expires_in: u32) -> String {
    format!("{}::{}", secret, expires_in)
}

pub fn needs_rotation(issued_at: u64, ttl: u64, now: u64) -> bool {
    now.saturating_sub(issued_at) > ttl
}
"#;
    std::fs::write(feature_wt.join("auth.rs"), commit_one).unwrap();
    repo.run_git_in(&feature_wt, &["add", "auth.rs"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Add token refresh logic"]);

    // Second commit: JWT validation
    let commit_two = r#"// JWT validation
pub fn validate_signature(payload: &str, signature: &str) -> bool {
    !payload.is_empty() && signature.len() > 12
}

pub fn decode_claims(token: &str) -> Option<&str> {
    token.split('.').nth(1)
}
"#;
    std::fs::write(feature_wt.join("jwt.rs"), commit_two).unwrap();
    repo.run_git_in(&feature_wt, &["add", "jwt.rs"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Implement JWT validation"]);

    // Third commit: tests
    let commit_three = r#"// Tests
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_rotates_secret() {
        let token = refresh("token", 30);
        assert!(token.contains("token::30"));
    }

    #[test]
    fn decode_claims_returns_payload() {
        let token = "header.payload.signature";
        assert_eq!(decode_claims(token), Some("payload"));
    }
}
"#;
    std::fs::write(feature_wt.join("auth_test.rs"), commit_three).unwrap();
    repo.run_git_in(&feature_wt, &["add", "auth_test.rs"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Add authentication tests"]);

    // Configure LLM in worktrunk config for deterministic, high-quality commit messages
    // On Windows, use .exe extension for the config-driven mock binary
    let llm_name = if cfg!(windows) { "llm.exe" } else { "llm" };
    let llm_path = bin_dir.join(llm_name);
    let llm_path_str = llm_path.to_slash_lossy();
    let worktrunk_config = format!(
        r#"
[commit.generation]
command = "{llm_path_str}"
"#
    );
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    // Merge with --yes to skip approval prompts for commands
    snapshot_merge_with_env(
        "readme_example_complex",
        &repo,
        &["main", "--yes"],
        Some(&feature_wt),
        Some(&bin_dir),
        &[],
    );
}

// NOTE: test_readme_example_hooks_pre_start and test_readme_example_hooks_pre_merge
// were removed - they're covered by PTY-based tests in shell_wrapper.rs that capture
// combined stdout/stderr for README examples.

// ============================================================================
// Docs-page example snapshots
//
// These drive the static command-output blocks on docs pages that are otherwise
// dominated by GIFs (merge.md, step.md, remove.md, hook.md). Each snapshot is
// threaded into the corresponding page via a `<!-- wt <cmd> (docs-example) -->`
// marker in `src/cli/mod.rs`; `readme_sync.rs` writes the plain output back
// into the source (for terminal `--help`) and also renders the colorized form
// for the docs site. Keep these scenarios realistic and concise — the output
// appears on public pages.
// ============================================================================

/// `wt merge` example for `docs/src/content/docs/merge.md` — pre-merge hook running
/// `cargo nextest run`, one-commit fast-forward merge, background cleanup.
#[rstest]
fn test_docs_merge_pre_merge_hook(mut repo: TestRepo) {
    repo.run_git(&["config", "worktrunk.hints.worktree-path", "true"]);

    let bin_dir = repo.root_path().join(".bin");
    fs::create_dir_all(&bin_dir).unwrap();
    crate::common::mock_commands::MockConfig::new("cargo")
        .command(
            "nextest",
            crate::common::mock_commands::MockResponse::output(
                "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.02s
     Summary [   0.002s] 2 tests run: 2 passed, 0 skipped
",
            ),
        )
        .write(&bin_dir);

    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        r#"[[pre-merge]]
test = "cargo nextest run"
"#,
    )
    .unwrap();
    repo.run_git(&["add", ".config/wt.toml", ".bin"]);
    repo.run_git(&["commit", "-m", "Add project config"]);

    let feature_wt = repo.add_worktree_with_commit(
        "hooks",
        "hook.rs",
        r#"//! Hook registration and dispatch.

use std::collections::HashMap;

/// A named hook handler.
pub struct Hook {
    pub name: String,
    pub kind: HookKind,
}

/// Hook invocation phase.
pub enum HookKind {
    PreMerge,
    PreRemove,
    PostCreate,
}

/// Registry of hooks keyed by name.
pub struct Registry {
    hooks: HashMap<String, Hook>,
}

impl Registry {
    pub fn new() -> Self {
        Self { hooks: HashMap::new() }
    }

    pub fn register(&mut self, hook: Hook) {
        self.hooks.insert(hook.name.clone(), hook);
    }
}
"#,
        "feat: add hook registration",
    );

    let directive_file = repo
        .root_path()
        .parent()
        .unwrap()
        .join(".wt-directive-docs-merge");
    fs::write(&directive_file, "").unwrap();

    let directive_file_str = directive_file.to_string_lossy().into_owned();
    snapshot_merge_with_env(
        "docs_merge_pre_merge_hook",
        &repo,
        &["--yes"],
        Some(&feature_wt),
        Some(&bin_dir),
        &[("WORKTRUNK_DIRECTIVE_CD_FILE", &directive_file_str)],
    );
}

/// `wt merge` example for `docs/src/content/docs/llm-commits.md` — three commits
/// squashed with an LLM-generated message, then merged to default branch.
#[rstest]
fn test_docs_merge_squash_llm(mut repo: TestRepo) {
    repo.run_git(&["config", "worktrunk.hints.worktree-path", "true"]);

    let feature_wt = repo.add_worktree("feature");

    fs::write(
        feature_wt.join("auth.rs"),
        "pub fn refresh(token: &str) -> String { token.to_string() }\npub fn validate_signature(_: &str) -> bool { true }\n",
    )
    .unwrap();
    fs::write(
        feature_wt.join("auth_test.rs"),
        "use super::*;\n#[test] fn refresh_rotates() { assert_eq!(refresh(\"t\"), \"t\"); }\n",
    )
    .unwrap();
    repo.run_git_in(&feature_wt, &["add", "auth.rs", "auth_test.rs"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Add token refresh logic"]);

    fs::write(
        feature_wt.join("jwt.rs"),
        "pub fn decode_claims(token: &str) -> Option<&str> { token.split('.').nth(1) }\npub fn encode(payload: &str) -> String { format!(\"h.{}.s\", payload) }\npub fn verify(_: &str, _: &str) -> bool { true }\n",
    )
    .unwrap();
    fs::write(
        feature_wt.join("jwt_test.rs"),
        "use super::*;\n#[test] fn decode_returns_payload() { assert_eq!(decode_claims(\"h.p.s\"), Some(\"p\")); }\n#[test] fn encode_wraps_payload() { assert_eq!(encode(\"p\"), \"h.p.s\"); }\n",
    )
    .unwrap();
    repo.run_git_in(&feature_wt, &["add", "jwt.rs", "jwt_test.rs"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Implement JWT validation"]);

    fs::write(
        feature_wt.join("integration_test.rs"),
        "use super::*;\n#[test] fn full_auth_flow() {\n    let tok = refresh(\"seed\");\n    assert!(validate_signature(&tok));\n    assert!(verify(&tok, \"sig\"));\n}\n",
    )
    .unwrap();
    repo.run_git_in(&feature_wt, &["add", "integration_test.rs"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Add authentication tests"]);

    let squash_message = "feat(auth): Implement JWT authentication system

Add comprehensive JWT token handling including validation, refresh
logic, and authentication tests.";

    let directive_file = repo
        .root_path()
        .parent()
        .unwrap()
        .join(".wt-directive-docs-merge-squash");
    fs::write(&directive_file, "").unwrap();
    let directive_file_str = directive_file.to_string_lossy().into_owned();

    snapshot_merge_with_env(
        "docs_merge_squash_llm",
        &repo,
        &[],
        Some(&feature_wt),
        None,
        &[
            (
                "WORKTRUNK_COMMIT__GENERATION__COMMAND",
                &format!("cat >/dev/null && echo '{squash_message}'"),
            ),
            ("WORKTRUNK_DIRECTIVE_CD_FILE", &directive_file_str),
        ],
    );
}

/// `wt step squash` example for `docs/src/content/docs/llm-commits.md` — three commits
/// squashed with an LLM-generated message.
#[rstest]
fn test_docs_step_squash_llm(mut repo: TestRepo) {
    repo.run_git(&["config", "worktrunk.hints.worktree-path", "true"]);

    let feature_wt = repo.add_worktree("feature");

    // Three commits in the feature worktree, totaling ~48 lines across 5 files.
    fs::write(
        feature_wt.join("auth.rs"),
        "pub fn refresh(token: &str) -> String { token.to_string() }\npub fn validate_signature(_: &str) -> bool { true }\n",
    )
    .unwrap();
    fs::write(
        feature_wt.join("auth_test.rs"),
        "use super::*;\n#[test] fn refresh_rotates() { assert_eq!(refresh(\"t\"), \"t\"); }\n",
    )
    .unwrap();
    repo.run_git_in(&feature_wt, &["add", "auth.rs", "auth_test.rs"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Add token refresh logic"]);

    fs::write(
        feature_wt.join("jwt.rs"),
        "pub fn decode_claims(token: &str) -> Option<&str> { token.split('.').nth(1) }\npub fn encode(payload: &str) -> String { format!(\"h.{}.s\", payload) }\npub fn verify(_: &str, _: &str) -> bool { true }\n",
    )
    .unwrap();
    fs::write(
        feature_wt.join("jwt_test.rs"),
        "use super::*;\n#[test] fn decode_returns_payload() { assert_eq!(decode_claims(\"h.p.s\"), Some(\"p\")); }\n#[test] fn encode_wraps_payload() { assert_eq!(encode(\"p\"), \"h.p.s\"); }\n",
    )
    .unwrap();
    repo.run_git_in(&feature_wt, &["add", "jwt.rs", "jwt_test.rs"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Implement JWT validation"]);

    fs::write(
        feature_wt.join("integration_test.rs"),
        "use super::*;\n#[test] fn full_auth_flow() {\n    let tok = refresh(\"seed\");\n    assert!(validate_signature(&tok));\n    assert!(verify(&tok, \"sig\"));\n}\n",
    )
    .unwrap();
    repo.run_git_in(&feature_wt, &["add", "integration_test.rs"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Add authentication tests"]);

    let squash_message = "feat(auth): Implement JWT authentication system

Add comprehensive JWT token handling including validation, refresh
logic, and authentication tests.";

    assert_cmd_snapshot!("docs_step_squash_llm", {
        let mut cmd = make_snapshot_cmd(&repo, "step", &["squash"], Some(&feature_wt));
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            format!("cat >/dev/null && echo '{squash_message}'"),
        );
        cmd
    });
}

/// `wt step commit` example for `docs/src/content/docs/step.md` and `docs/src/content/docs/llm-commits.md`.
/// Feature worktree with two staged files + LLM-generated commit message.
#[rstest]
fn test_docs_step_commit_llm(mut repo: TestRepo) {
    repo.run_git(&["config", "worktrunk.hints.worktree-path", "true"]);

    let feature_wt = repo.add_worktree("feature");

    fs::write(
        feature_wt.join("validation.rs"),
        r#"//! Input validation helpers.

/// Returns true if the value is strictly positive.
pub fn is_positive(n: i64) -> bool {
    n > 0
}

/// Returns true if the string has at least one non-whitespace character.
pub fn is_non_empty(s: &str) -> bool {
    !s.trim().is_empty()
}
"#,
    )
    .unwrap();
    fs::write(
        feature_wt.join("validation_test.rs"),
        r#"use super::*;

#[test]
fn accepts_positive_numbers() {
    assert!(is_positive(1));
    assert!(!is_positive(0));
    assert!(!is_positive(-1));
}

#[test]
fn accepts_non_empty_strings() {
    assert!(is_non_empty("hello"));
    assert!(!is_non_empty(""));
    assert!(!is_non_empty("   "));
}
"#,
    )
    .unwrap();
    repo.run_git_in(&feature_wt, &["add", "validation.rs", "validation_test.rs"]);

    assert_cmd_snapshot!("docs_step_commit_llm", {
        let mut cmd = make_snapshot_cmd(&repo, "step", &["commit"], Some(&feature_wt));
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'feat(validation): add input validation utilities'",
        );
        cmd
    });
}

#[rstest]
fn test_merge_no_commit_with_dirty_tree(mut repo: TestRepo) {
    // Create a feature worktree with a commit
    let feature_wt = repo.add_worktree_with_commit(
        "feature",
        "committed.txt",
        "committed content",
        "Add committed file",
    );

    // Add uncommitted changes
    fs::write(feature_wt.join("uncommitted.txt"), "uncommitted content").unwrap();
    let target_tip = repo.git_output(&["rev-parse", "main"]);
    let source_tip = repo.git_output(&["rev-parse", "feature"]);

    // Try to merge with --no-commit (should fail - dirty tree)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--no-commit"],
        Some(&feature_wt)
    ));

    assert_eq!(repo.git_output(&["rev-parse", "main"]), target_tip);
    assert_eq!(repo.git_output(&["rev-parse", "feature"]), source_tip);
    assert!(feature_wt.exists(), "failed merge must keep the worktree");
    assert!(
        feature_wt.join("uncommitted.txt").exists(),
        "failed merge must keep uncommitted files"
    );
    assert!(
        repo.git_output(&["stash", "list"]).is_empty(),
        "failed merge must not create a stash"
    );
}

/// `status.showUntrackedFiles` controls presentation, not whether a destructive
/// merge cleanup may discard files. `--no-commit` must reject the hidden file
/// before changing either branch or removing the source worktree.
#[rstest]
fn test_merge_no_commit_refuses_untracked_files_hidden_by_user_config(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree_with_commit(
        "feature",
        "committed.txt",
        "committed content",
        "Add committed file",
    );
    repo.run_git(&["config", "status.showUntrackedFiles", "no"]);
    fs::write(feature_wt.join("precious.txt"), "uncommitted work").unwrap();

    let hidden = repo
        .git_command()
        .args(["status", "--porcelain"])
        .current_dir(&feature_wt)
        .run()
        .unwrap();
    assert!(
        hidden.stdout.is_empty(),
        "the fixture must demonstrate that the user setting hides the file"
    );
    let forced = repo
        .git_command()
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .current_dir(&feature_wt)
        .run()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&forced.stdout).contains("?? precious.txt"),
        "the explicit safety query must reveal the untracked file"
    );

    let target_tip = repo.git_output(&["rev-parse", "main"]);
    let source_tip = repo.git_output(&["rev-parse", "feature"]);
    let output = repo
        .wt_command()
        .args(["merge", "main", "--no-commit"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !output.status.success(),
        "merge must refuse hidden untracked files before cleanup; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("has uncommitted changes") && stderr.contains("precious.txt"),
        "the dirty-worktree gate must explain the refusal; stderr:\n{stderr}"
    );
    assert_eq!(repo.git_output(&["rev-parse", "main"]), target_tip);
    assert_eq!(repo.git_output(&["rev-parse", "feature"]), source_tip);
    assert!(feature_wt.exists(), "failed merge must keep the worktree");
    assert!(
        feature_wt.join("precious.txt").exists(),
        "the hidden untracked file must remain recoverable"
    );
}

#[rstest]
fn test_merge_no_commits(mut repo: TestRepo) {
    let repo = &mut repo;

    // Create a feature worktree with NO commits (just branched from main)
    let feature_wt = repo.add_worktree("no-commits");

    // Merge without any commits - should skip both squashing and rebasing
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_no_commits_with_changes(mut repo: TestRepo) {
    let repo = &mut repo;

    // Create a feature worktree with NO commits but WITH uncommitted changes
    let feature_wt = repo.add_worktree("no-commits-dirty");
    fs::write(feature_wt.join("newfile.txt"), "new content").unwrap();

    // Merge - should commit the changes, skip squashing (only 1 commit), and skip rebasing (at merge base)
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_rebase_fast_forward(mut repo: TestRepo) {
    // Test fast-forward case: branch has no commits, main moved ahead
    // Should show "Fast-forwarded to main" without progress message

    // Create a feature worktree with NO commits (just branched from main)
    let feature_wt = repo.add_worktree("fast-forward-test");

    // Advance main with a new commit (in the primary worktree which is on main)
    fs::write(repo.root_path().join("main-update.txt"), "main content").unwrap();
    repo.run_git(&["add", "main-update.txt"]);
    repo.run_git(&["commit", "-m", "Update main"]);

    // Merge - should fast-forward (no commits to replay)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_rebase_true_rebase(mut repo: TestRepo) {
    // Test true rebase case: branch has commits and main moved ahead
    // Should show "Rebasing onto main..." progress message

    // Create a feature worktree with a commit
    let feature_wt = repo.add_worktree_with_commit(
        "true-rebase-test",
        "feature.txt",
        "feature content",
        "Add feature",
    );

    // Advance main with a new commit (in the primary worktree which is on main)
    fs::write(repo.root_path().join("main-update.txt"), "main content").unwrap();
    repo.run_git(&["add", "main-update.txt"]);
    repo.run_git(&["commit", "-m", "Update main"]);

    // Merge - should show rebasing progress (has commits to replay)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

/// `rebase.updateRefs` would also move a branch stacked inside the rebased
/// range; `wt step rebase` rewrites only the worktree's own branch.
#[rstest]
fn test_step_rebase_leaves_stacked_branches(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");
    repo.commit_in_worktree(&feature_wt, "base.txt", "base\n", "Stack base");
    repo.run_git_in(&feature_wt, &["branch", "stacked"]);
    repo.commit_in_worktree(&feature_wt, "top.txt", "top\n", "Stack top");
    fs::write(repo.root_path().join("main-update.txt"), "main\n").unwrap();
    repo.run_git(&["add", "main-update.txt"]);
    repo.run_git(&["commit", "--message", "Update main"]);
    repo.run_git(&["config", "rebase.updateRefs", "true"]);
    let stacked_before = repo.git_output(&["rev-parse", "stacked"]);

    let output = make_snapshot_cmd(&repo, "step", &["rebase", "main"], Some(&feature_wt))
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(repo.git_output(&["rev-parse", "stacked"]), stacked_before);
    assert_eq!(
        repo.git_output(&["merge-base", "main", "feature"]),
        repo.git_output(&["rev-parse", "main"]),
        "feature should be rebased onto main"
    );
}

// =============================================================================
// --no-rebase tests
// =============================================================================

fn add_merge_shaped_feature(repo: &mut TestRepo) -> PathBuf {
    let feature_wt =
        repo.add_worktree_with_commit("feature", "feature.txt", "feature content", "Add feature");
    let _side_wt =
        repo.add_worktree_with_commit("side", "side.txt", "side content", "Add side change");
    repo.run_git_in(
        &feature_wt,
        &["merge", "--no-ff", "side", "-m", "Merge side into feature"],
    );
    feature_wt
}

#[rstest]
fn test_merge_no_rebase_when_already_rebased(merge_scenario: (TestRepo, PathBuf)) {
    // Feature branch is based on main (no divergence), so --no-rebase should succeed
    let (repo, feature_wt) = merge_scenario;

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--no-rebase"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_no_commit_no_rebase_preserves_merge_graph(mut repo: TestRepo) {
    let feature_wt = add_merge_shaped_feature(&mut repo);

    let source_tip = repo.git_output(&["rev-parse", "feature"]);
    let source_graph = repo.git_output(&["rev-list", "--parents", "feature"]);
    let commit_count = repo.git_output(&["rev-list", "--count", "feature"]);

    let output = repo
        .wt_command()
        .args([
            "merge",
            "main",
            "--no-commit",
            "--no-rebase",
            "--no-remove",
            "--no-hooks",
            "--format=json",
        ])
        .current_dir(&feature_wt)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "merge failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["committed"], false);
    assert_eq!(json["squashed"], false);
    assert_eq!(json["rebased"], false);
    assert_eq!(json["removed"], false);
    assert_eq!(repo.git_output(&["rev-parse", "main"]), source_tip);
    assert_eq!(repo.git_output(&["rev-parse", "feature"]), source_tip);
    assert_eq!(
        repo.git_output(&["rev-list", "--parents", "feature"]),
        source_graph
    );
    assert_eq!(
        repo.git_output(&["rev-list", "--count", "feature"]),
        commit_count
    );
}

#[rstest]
fn test_merge_no_commit_no_rebase_removes_merge_shaped_worktree(mut repo: TestRepo) {
    let feature_wt = add_merge_shaped_feature(&mut repo);
    let source_tip = repo.git_output(&["rev-parse", "feature"]);
    let source_graph = repo.git_output(&["rev-list", "--parents", "feature"]);

    let output = repo
        .wt_command()
        .args([
            "merge",
            "main",
            "--no-commit",
            "--no-rebase",
            "--no-hooks",
            "--format=json",
        ])
        .current_dir(&feature_wt)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "merge failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["removed"], true);
    assert_eq!(repo.git_output(&["rev-parse", "main"]), source_tip);
    assert_eq!(
        repo.git_output(&["rev-list", "--parents", "main"]),
        source_graph
    );
    wait_for_worktree_removed(&feature_wt);
    let feature_ref = repo
        .git_command()
        .args(["show-ref", "--verify", "--quiet", "refs/heads/feature"])
        .run()
        .unwrap();
    assert!(
        !feature_ref.status.success(),
        "removed source branch should no longer exist"
    );
}

/// `wt merge --no-ff` builds its merge commit with `commit-tree`, which ignores
/// `commit.gpgSign`, so it asks for the signature `git merge --no-ff` would add.
#[cfg(unix)]
#[rstest]
fn test_merge_no_ff_signs_merge_commit(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;
    let key = repo.root_path().parent().unwrap().join("signing-key");
    let keygen = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .output()
        .unwrap();
    assert!(keygen.status.success(), "{keygen:?}");
    repo.run_git(&["config", "gpg.format", "ssh"]);
    repo.run_git(&["config", "user.signingKey", key.to_str().unwrap()]);
    repo.run_git(&["config", "commit.gpgSign", "true"]);

    let output = repo
        .wt_command()
        .args(["merge", "main", "--no-ff", "--no-remove", "--no-hooks"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        repo.git_output(&["show", "--no-patch", "--format=%P", "main"])
            .split(' ')
            .count(),
        2
    );
    assert!(
        repo.git_output(&["cat-file", "commit", "main"])
            .contains("\ngpgsig "),
        "the merge commit must carry a signature"
    );
}

#[rstest]
fn test_merge_shaped_no_ff_no_rebase_preserves_source_graph(mut repo: TestRepo) {
    let feature_wt = add_merge_shaped_feature(&mut repo);
    let target_tip = repo.git_output(&["rev-parse", "main"]);
    let source_tip = repo.git_output(&["rev-parse", "feature"]);
    let source_tree = repo.git_output(&["rev-parse", "feature^{tree}"]);
    let source_graph = repo.git_output(&["rev-list", "--parents", "feature"]);

    let output = repo
        .wt_command()
        .args([
            "merge",
            "main",
            "--no-commit",
            "--no-rebase",
            "--no-ff",
            "--no-remove",
            "--no-hooks",
            "--format=json",
        ])
        .current_dir(&feature_wt)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "merge failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let target_after = repo.git_output(&["rev-parse", "main"]);
    assert_ne!(target_after, source_tip, "--no-ff should create a commit");
    assert_eq!(
        repo.git_output(&["show", "-s", "--format=%P", "main"]),
        format!("{target_tip} {source_tip}")
    );
    assert_eq!(repo.git_output(&["rev-parse", "main^{tree}"]), source_tree);
    assert_eq!(repo.git_output(&["rev-parse", "feature"]), source_tip);
    assert_eq!(
        repo.git_output(&["rev-list", "--parents", "feature"]),
        source_graph
    );
}

#[rstest]
fn test_merge_shaped_default_flags_still_squash(mut repo: TestRepo) {
    let feature_wt = add_merge_shaped_feature(&mut repo);
    let original_source_tip = repo.git_output(&["rev-parse", "feature"]);

    let output = repo
        .wt_command()
        .args([
            "merge",
            "main",
            "--no-remove",
            "--no-hooks",
            "--format=json",
        ])
        .current_dir(&feature_wt)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "merge failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["squashed"], true);
    let rewritten_source_tip = repo.git_output(&["rev-parse", "feature"]);
    assert_ne!(rewritten_source_tip, original_source_tip);
    assert_eq!(
        repo.git_output(&["rev-parse", "main"]),
        rewritten_source_tip
    );
    assert_eq!(
        repo.git_output(&["show", "-s", "--format=%P", "main"])
            .split_whitespace()
            .count(),
        1,
        "default squash result should remain linear"
    );
}

#[rstest]
fn test_merge_no_rebase_when_not_rebased(mut repo: TestRepo) {
    // Create a feature worktree with a commit
    let feature_wt = repo.add_worktree_with_commit(
        "not-rebased-test",
        "feature.txt",
        "feature content",
        "Add feature",
    );

    // Advance main with a new commit (makes feature branch diverge)
    fs::write(repo.root_path().join("main-update.txt"), "main content").unwrap();
    repo.run_git(&["add", "main-update.txt"]);
    repo.run_git(&["commit", "-m", "Update main"]);
    let target_tip = repo.git_output(&["rev-parse", "main"]);
    let source_tip = repo.git_output(&["rev-parse", "not-rebased-test"]);

    // --no-rebase should fail because feature is not rebased onto main
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--no-rebase"],
        Some(&feature_wt)
    ));

    assert_eq!(repo.git_output(&["rev-parse", "main"]), target_tip);
    assert_eq!(
        repo.git_output(&["rev-parse", "not-rebased-test"]),
        source_tip
    );
    assert!(feature_wt.exists(), "failed merge must keep the worktree");
    assert!(
        repo.git_output(&["stash", "list"]).is_empty(),
        "a failed merge must not write to the stash list"
    );
}

#[rstest]
fn test_merge_no_commit_no_rebase_rejects_unrelated_history(repo: TestRepo) {
    let orphan_wt = repo.root_path().parent().unwrap().join("repo.orphan-merge");
    let add = repo
        .git_command()
        .args([
            "worktree",
            "add",
            "--orphan",
            "-b",
            "orphan-merge",
            orphan_wt.to_str().unwrap(),
        ])
        .run()
        .unwrap();
    assert!(
        add.status.success(),
        "git worktree add --orphan failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    fs::write(orphan_wt.join("orphan.txt"), "unrelated content").unwrap();
    repo.run_git_in(&orphan_wt, &["add", "orphan.txt"]);
    repo.run_git_in(&orphan_wt, &["commit", "-m", "Create unrelated history"]);

    let target_tip = repo.git_output(&["rev-parse", "main"]);
    let source_tip = repo.git_output(&["rev-parse", "orphan-merge"]);
    let output = repo
        .wt_command()
        .args([
            "merge",
            "main",
            "--no-commit",
            "--no-rebase",
            "--no-remove",
            "--no-hooks",
        ])
        .current_dir(&orphan_wt)
        .output()
        .unwrap();

    assert!(!output.status.success(), "unrelated history must fail");
    assert_eq!(repo.git_output(&["rev-parse", "main"]), target_tip);
    assert_eq!(repo.git_output(&["rev-parse", "orphan-merge"]), source_tip);
    assert!(orphan_wt.exists(), "failed merge must keep the worktree");
    assert!(
        repo.git_output(&["stash", "list"]).is_empty(),
        "a failed merge must not write to the stash list"
    );
}

#[rstest]
fn test_merge_target_diverges_during_pre_merge_hook(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree_with_commit(
        "feature-race",
        "feature.txt",
        "feature content",
        "Add feature",
    );
    let post_merge_marker = repo.root_path().join("post-merge-race-ran");
    fs::create_dir_all(feature_wt.join(".config")).unwrap();
    fs::write(
        feature_wt.join(".config/wt.toml"),
        r#"pre-merge = "git -C {{ target_worktree_path }} commit --allow-empty -m concurrent-main"
post-merge = "touch {{ repo_path }}/post-merge-race-ran"
"#,
    )
    .unwrap();
    repo.run_git_in(&feature_wt, &["add", ".config/wt.toml"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Add merge race hooks"]);

    let target_before = repo.git_output(&["rev-parse", "main"]);
    let source_tip = repo.git_output(&["rev-parse", "feature-race"]);
    let output = repo
        .wt_command()
        .args([
            "merge",
            "main",
            "--no-rebase",
            "--no-squash",
            "--no-remove",
            "--yes",
        ])
        .current_dir(&feature_wt)
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "target divergence introduced by pre-merge must fail"
    );
    let target_after = repo.git_output(&["rev-parse", "main"]);
    assert_ne!(target_after, target_before);
    assert_eq!(
        repo.git_output(&["show", "-s", "--format=%s", "main"]),
        "concurrent-main"
    );
    assert_eq!(repo.git_output(&["rev-parse", "feature-race"]), source_tip);
    assert!(feature_wt.exists(), "failed merge must skip cleanup");
    assert!(
        repo.git_output(&["stash", "list"]).is_empty(),
        "a failed merge must not write to the stash list"
    );
    assert!(
        !post_merge_marker.exists(),
        "post-merge must not run after final ancestry rejection"
    );
}

#[rstest]
fn test_merge_primary_on_different_branch(mut repo: TestRepo) {
    repo.switch_primary_to("develop");
    assert_eq!(repo.current_branch(), "develop");

    // Create a feature worktree and make a commit
    let feature_wt = repo.add_worktree_with_commit(
        "feature-from-develop",
        "feature.txt",
        "feature content",
        "Add feature file",
    );

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));

    // Verify primary stayed on develop (we don't switch branches, only worktrees)
    assert_eq!(repo.current_branch(), "develop");
}

#[rstest]
fn test_merge_primary_on_different_branch_dirty(mut repo: TestRepo) {
    // Make main and develop diverge - modify file.txt on main
    fs::write(repo.root_path().join("file.txt"), "main version").unwrap();
    repo.run_git(&["add", "file.txt"]);
    repo.run_git(&["commit", "-m", "Update file on main"]);

    // Create a develop branch from the previous commit (before the main update)
    let base_commit = String::from_utf8_lossy(
        &repo
            .git_command()
            .args(["rev-parse", "HEAD~1"])
            .run()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string();
    repo.run_git(&["switch", "-c", "develop", &base_commit]);

    // Modify file.txt in develop (uncommitted) to a different value
    // This will conflict when trying to switch to main
    fs::write(repo.root_path().join("file.txt"), "develop local changes").unwrap();

    // Create a feature worktree and make a commit
    let feature_wt = repo.add_worktree_with_commit(
        "feature-dirty-primary",
        "feature.txt",
        "feature content",
        "Add feature file",
    );

    // Try to merge to main - should fail because primary has uncommitted changes that conflict
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

/// `wt merge` resolves both teardown hooks from the invoking worktree — the
/// feature worktree `wt merge` ran in. `post-merge` runs in the merge
/// destination and `pre-remove` in the feature worktree, but both select their
/// commands from the feature worktree's `.config/wt.toml`. `main` — the
/// destination — has no project config, so a destination-sourced `post-merge`
/// would select nothing and its marker would never appear.
#[rstest]
fn test_merge_teardown_hooks_read_invoking_worktree_config(mut repo: TestRepo) {
    use crate::common::wait_for_file_content;

    let pre_remove_marker = repo.root_path().join("pre-remove-ran.txt");
    let post_merge_marker = repo.root_path().join("post-merge-ran.txt");

    // Both hooks live only in the feature worktree's `.config/wt.toml`. `main`
    // — the merge destination — has no project config, so `post-merge` fires
    // only by resolving against the invoking feature worktree's config.
    let feature_wt = repo.add_worktree_with_commit("feature-pm", "feature.txt", "x", "feat: x");
    let config_body = format!(
        r#"pre-remove = "echo 'removing {{{{ branch }}}}' > {}"
[post-merge]
sync = "echo 'merged {{{{ branch }}}}' > {}"
"#,
        pre_remove_marker.to_slash_lossy(),
        post_merge_marker.to_slash_lossy(),
    );
    std::fs::create_dir_all(feature_wt.join(".config")).unwrap();
    std::fs::write(feature_wt.join(".config/wt.toml"), &config_body).unwrap();
    repo.run_git_in(&feature_wt, &["add", ".config/wt.toml"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Add merge hooks"]);

    let output = repo
        .wt_command()
        .current_dir(&feature_wt)
        .args(["merge", "--yes"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt merge failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    wait_for_file_content(&post_merge_marker);
    assert_eq!(
        std::fs::read_to_string(&post_merge_marker).unwrap().trim(),
        "merged feature-pm",
        "post-merge runs in the destination but selects its config from the \
         invoking feature worktree"
    );
    // pre-remove runs synchronously in the feature worktree before removal.
    assert_eq!(
        std::fs::read_to_string(&pre_remove_marker).unwrap().trim(),
        "removing feature-pm",
        "pre-remove should run from the invoking feature worktree's config"
    );
}

#[rstest]
fn test_merge_pre_remove_dirty_mutation_aborts_cleanup(mut repo: TestRepo) {
    repo.write_project_config(r#"pre-remove = "echo late > late.txt""#);
    repo.commit("Add pre-remove hook");

    let branch = "feature-pre-remove-dirty";
    let feature_wt = repo.add_worktree_with_commit(branch, "feature.txt", "x", "feat: x");

    let output = repo
        .wt_command()
        .current_dir(&feature_wt)
        .args(["merge", "--yes", "--format=json"])
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "wt merge should fail cleanup after pre-remove dirties the worktree"
    );
    assert!(
        feature_wt.join("late.txt").exists(),
        "dirty file from pre-remove hook should be preserved"
    );
    assert!(
        feature_wt.exists(),
        "dirty feature worktree should not be removed"
    );
    repo.run_git(&["rev-parse", "--verify", &format!("refs/heads/{branch}")]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["merged"], true);
    assert!(json["removed"].is_null());
    assert_eq!(
        repo.git_output(&["rev-parse", "main"]),
        repo.git_output(&["rev-parse", branch])
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Cannot remove worktree") && stderr.contains("late.txt"),
        "expected dirty-worktree cleanup failure, got:\n{stderr}"
    );
}

#[rstest]
fn test_merge_pre_remove_new_commit_keeps_branch(mut repo: TestRepo) {
    repo.write_project_config(
        r#"pre-remove = "sh -c 'printf late > late-commit.txt && git add late-commit.txt && git commit -m late-pre-remove'""#,
    );
    repo.commit("Add pre-remove hook");

    let branch = "feature-pre-remove-commit";
    let feature_wt = repo.add_worktree_with_commit(branch, "feature.txt", "x", "feat: x");

    let output = repo
        .wt_command()
        .current_dir(&feature_wt)
        .args(["merge", "--yes"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "wt merge failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    wait_for_worktree_removed(&feature_wt);

    let branch_ref = format!("refs/heads/{branch}");
    repo.run_git(&["rev-parse", "--verify", &branch_ref]);
    let late_file = repo.git_output(&["show", "--format=", "--name-only", &branch_ref]);
    assert!(
        late_file.lines().any(|line| line == "late-commit.txt"),
        "branch should retain the pre-remove hook commit"
    );
}

#[rstest]
fn test_merge_to_non_default_target(repo: TestRepo) {
    // Switch back to main and add a commit there
    repo.run_git(&["switch", "main"]);
    std::fs::write(repo.root_path().join("main-file.txt"), "main content").unwrap();
    repo.run_git(&["add", "main-file.txt"]);
    repo.run_git(&["commit", "-m", "Add main-specific file"]);

    // Create a staging branch from BEFORE the main commit
    let base_commit = String::from_utf8_lossy(
        &repo
            .git_command()
            .args(["rev-parse", "HEAD~1"])
            .run()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string();
    repo.run_git(&["switch", "-c", "staging", &base_commit]);

    // Add a commit to staging to make it different from main
    std::fs::write(repo.root_path().join("staging-file.txt"), "staging content").unwrap();
    repo.run_git(&["add", "staging-file.txt"]);
    repo.run_git(&["commit", "-m", "Add staging-specific file"]);

    // Switch back to main before creating the staging worktree
    repo.run_git(&["switch", "main"]);

    // Create a worktree for staging
    let staging_wt = repo.root_path().parent().unwrap().join("repo.staging-wt");
    repo.run_git(&["worktree", "add", staging_wt.to_str().unwrap(), "staging"]);

    // Create a feature worktree from the base commit (before both main and staging diverged)
    let feature_wt = repo
        .root_path()
        .parent()
        .unwrap()
        .join("repo.feature-for-staging");
    repo.run_git(&[
        "worktree",
        "add",
        feature_wt.to_str().unwrap(),
        "-b",
        "feature-for-staging",
        &base_commit,
    ]);

    std::fs::write(feature_wt.join("feature.txt"), "feature content").unwrap();
    repo.run_git_in(&feature_wt, &["add", "feature.txt"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "Add feature for staging"]);

    // Merge to staging explicitly (NOT to main)
    // This should rebase onto staging (which has staging-file.txt)
    // NOT onto main (which has main-file.txt)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["staging"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_squash_with_working_tree_creates_backup(mut repo: TestRepo) {
    let repo = &mut repo;

    // Create a feature worktree with multiple commits
    let feature_wt = repo.add_worktree("feature");

    // First commit
    std::fs::write(feature_wt.join("file1.txt"), "content 1").unwrap();
    repo.run_git_in(&feature_wt, &["add", "file1.txt"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "feat: add file 1"]);

    // Second commit
    std::fs::write(feature_wt.join("file2.txt"), "content 2").unwrap();
    repo.run_git_in(&feature_wt, &["add", "file2.txt"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "feat: add file 2"]);

    // Add uncommitted tracked changes that will be included in the squash
    std::fs::write(feature_wt.join("file1.txt"), "updated content 1").unwrap();

    // Merge with squash (default behavior)
    // This should create a backup before squashing because there are uncommitted changes
    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(repo, "merge", &["main"], Some(&feature_wt));
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'fix: update files'",
        );
        cmd
    });

    // Verify that a backup was created in the reflog
    // Note: The worktree has been removed by the merge, so we check from the repo root
    let output = repo
        .git_command()
        .args(["reflog", "show", "refs/wt-backup/feature"])
        .run()
        .unwrap();

    let reflog = String::from_utf8_lossy(&output.stdout);
    assert!(
        reflog.contains("feature → main (squash)"),
        "Expected backup in reflog, but reflog was: {}",
        reflog
    );

    wait_for_worktree_removed(&feature_wt);
    let merged_head = repo.git_output(&["rev-parse", "main"]);
    let backup = repo.git_output(&["rev-parse", "refs/wt-backup/feature"]);
    let repository = worktrunk::git::Repository::at(repo.root_path()).unwrap();
    let recovery_branch = format!("recovery/{}", repository.short_sha(&backup).unwrap());
    let output = repo
        .wt_command()
        .args([
            "switch",
            "--create",
            "--base",
            &backup,
            "--no-hooks",
            &recovery_branch,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let recovered = repository
        .worktree_for_branch(&recovery_branch)
        .unwrap()
        .unwrap();
    assert_eq!(
        fs::read_to_string(recovered.join("file1.txt")).unwrap(),
        "updated content 1"
    );
    assert_eq!(repo.git_output(&["rev-parse", "main"]), merged_head);
}

/// The printed backup recovery command restores captured content and history
/// in another worktree, preserving edits and staging made after the squash.
#[rstest]
fn test_squash_backup_recovery_preserves_live_changes(mut repo: TestRepo) {
    fs::write(repo.root_path().join("tracked.txt"), "base\n").unwrap();
    fs::write(repo.root_path().join("unstaged.txt"), "base\n").unwrap();
    repo.commit("base files");
    let branch = "feature/recovery";
    let worktree = repo.add_worktree(branch);
    fs::write(worktree.join("tracked.txt"), "first\n").unwrap();
    repo.run_git_in(&worktree, &["add", "."]);
    repo.run_git_in(&worktree, &["commit", "-m", "first"]);
    fs::write(worktree.join("committed.txt"), "second\n").unwrap();
    repo.run_git_in(&worktree, &["add", "."]);
    repo.run_git_in(&worktree, &["commit", "-m", "second"]);
    let old_head = repo.git_output(&["rev-parse", branch]);

    fs::write(worktree.join("tracked.txt"), "staged snapshot\n").unwrap();
    repo.run_git_in(&worktree, &["add", "tracked.txt"]);
    fs::write(worktree.join("unstaged.txt"), "unstaged draft\n").unwrap();
    fs::write(worktree.join("draft.txt"), "untracked draft\n").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "squash", "--stage=none", "--no-hooks"])
        .current_dir(&worktree)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("refs/wt-backup/feature/recovery"),
        "{stderr}"
    );
    let recovery = stderr
        .lines()
        .find_map(|line| line.strip_prefix("↳ To recover in a new worktree, run "))
        .expect("a copyable backup recovery command");

    // Running the advice from main must not move main to the old feature tip.
    let main_before = repo.git_output(&["rev-parse", "main"]);
    let feature_before = repo.git_output(&["rev-parse", branch]);
    // A later backup can advance the named ref; the printed SHA still selects
    // the original saved index and history.
    repo.run_git(&[
        "update-ref",
        "refs/wt-backup/feature/recovery",
        &main_before,
    ]);
    fs::write(worktree.join("tracked.txt"), "new staged edit\n").unwrap();
    repo.run_git_in(&worktree, &["add", "tracked.txt"]);
    let index_before = repo
        .git_command()
        .args(["write-tree"])
        .current_dir(&worktree)
        .run()
        .unwrap()
        .stdout;

    let output = repo
        .wt_command()
        .args(recovery.strip_prefix("wt ").unwrap().split_whitespace())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let recovery_branch = recovery.split_whitespace().last().unwrap();
    let recovered = worktrunk::git::Repository::at(repo.root_path())
        .unwrap()
        .worktree_for_branch(recovery_branch)
        .unwrap()
        .unwrap();
    assert_eq!(
        repo.git_output(&["rev-parse", &format!("{recovery_branch}^")]),
        old_head
    );
    assert_eq!(
        fs::read_to_string(recovered.join("tracked.txt")).unwrap(),
        "staged snapshot\n"
    );
    assert_eq!(
        fs::read_to_string(recovered.join("unstaged.txt")).unwrap(),
        "base\n"
    );
    assert!(!recovered.join("draft.txt").exists());
    assert_eq!(repo.git_output(&["rev-parse", "main"]), main_before);
    assert_eq!(repo.git_output(&["rev-parse", branch]), feature_before);
    assert_eq!(
        repo.git_command()
            .args(["write-tree"])
            .current_dir(&worktree)
            .run()
            .unwrap()
            .stdout,
        index_before
    );
    assert_eq!(
        fs::read_to_string(worktree.join("unstaged.txt")).unwrap(),
        "unstaged draft\n"
    );
    assert_eq!(
        fs::read_to_string(worktree.join("tracked.txt")).unwrap(),
        "new staged edit\n"
    );
    assert_eq!(
        fs::read_to_string(worktree.join("draft.txt")).unwrap(),
        "untracked draft\n"
    );

    // Squash another staged edit on the same source, then follow its new
    // recovery advice. An earlier recovery must not block the later snapshot.
    let first_recovery_head = repo.git_output(&["rev-parse", recovery_branch]);
    let output = repo
        .wt_command()
        .args(["step", "squash", "--stage=none", "--no-hooks"])
        .current_dir(&worktree)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "{stderr}");
    let second_recovery = stderr
        .lines()
        .find_map(|line| line.strip_prefix("↳ To recover in a new worktree, run "))
        .expect("a copyable backup recovery command");
    let second_recovery_branch = second_recovery.split_whitespace().last().unwrap();
    let source_head = repo.git_output(&["rev-parse", branch]);
    fs::write(worktree.join("tracked.txt"), "latest live edit\n").unwrap();
    repo.run_git_in(&worktree, &["add", "tracked.txt"]);
    let live_index = repo
        .git_command()
        .args(["write-tree"])
        .current_dir(&worktree)
        .run()
        .unwrap()
        .stdout;

    let output = repo
        .wt_command()
        .args(
            second_recovery
                .strip_prefix("wt ")
                .unwrap()
                .split_whitespace(),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_ne!(recovery_branch, second_recovery_branch);
    let second_recovered = worktrunk::git::Repository::at(repo.root_path())
        .unwrap()
        .worktree_for_branch(second_recovery_branch)
        .unwrap()
        .unwrap();
    assert_eq!(
        fs::read_to_string(second_recovered.join("tracked.txt")).unwrap(),
        "new staged edit\n"
    );
    assert_eq!(
        fs::read_to_string(recovered.join("tracked.txt")).unwrap(),
        "staged snapshot\n"
    );
    assert_eq!(
        repo.git_output(&["rev-parse", recovery_branch]),
        first_recovery_head
    );
    assert_eq!(repo.git_output(&["rev-parse", "main"]), main_before);
    assert_eq!(repo.git_output(&["rev-parse", branch]), source_head);
    assert_eq!(
        repo.git_command()
            .args(["write-tree"])
            .current_dir(&worktree)
            .run()
            .unwrap()
            .stdout,
        live_index
    );
    assert_eq!(
        fs::read_to_string(worktree.join("tracked.txt")).unwrap(),
        "latest live edit\n"
    );
    assert_eq!(
        fs::read_to_string(worktree.join("unstaged.txt")).unwrap(),
        "unstaged draft\n"
    );
    assert_eq!(
        fs::read_to_string(worktree.join("draft.txt")).unwrap(),
        "untracked draft\n"
    );
}

/// A staged submodule bump that `submodule.<name>.ignore = all` hides from
/// porcelain is still squashed in and backed up, whatever the branch's commits
/// add up to: the backup snapshots the index with plumbing, which that config
/// cannot hide. `None` restores the file's content from main, so the last case's
/// commits cancel out and the bump is all that remains.
#[rstest]
#[case::two_commits(&[("a.txt", Some("a")), ("b.txt", Some("b"))], "a.txt\nb.txt\nsub")]
#[case::one_commit(&[("a.txt", Some("a"))], "a.txt\nsub")]
#[case::commits_cancel_out(&[("file.txt", Some("changed")), ("file.txt", None)], "sub")]
fn test_step_squash_backs_up_submodule_bump_hidden_by_ignore(
    mut repo: TestRepo,
    #[case] commits: &[(&str, Option<&str>)],
    #[case] squashed_paths: &str,
) {
    use worktrunk::git::PlumbingDiff;

    // A gitlink `sub` on main; uninitialized, so no clone is needed.
    fs::write(
        repo.root_path().join(".gitmodules"),
        "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n",
    )
    .unwrap();
    let old_pointer = repo.git_output(&["rev-parse", "HEAD"]);
    repo.run_git(&["add", ".gitmodules"]);
    repo.run_git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{old_pointer},sub"),
    ]);
    repo.run_git(&["commit", "-m", "add submodule"]);
    repo.run_git(&["config", "submodule.sub.ignore", "all"]);

    let feature_wt = repo.add_worktree("feature");
    for (i, (file, content)) in commits.iter().enumerate() {
        match content {
            Some(content) => fs::write(feature_wt.join(file), content).unwrap(),
            None => repo.run_git_in(&feature_wt, &["checkout", "main", "--", file]),
        }
        repo.run_git_in(&feature_wt, &["add", file]);
        repo.run_git_in(&feature_wt, &["commit", "-m", &format!("commit {i}")]);
    }
    let pre_squash_tip = repo.git_output(&["rev-parse", "feature"]);
    let new_pointer = repo.git_output(&["rev-parse", "main"]);
    repo.run_git_in(
        &feature_wt,
        &[
            "update-index",
            "--cacheinfo",
            &format!("160000,{new_pointer},sub"),
        ],
    );

    let output = repo
        .wt_command()
        .args(["step", "squash", "--no-hooks"])
        .current_dir(&feature_wt)
        .env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'feat: combined'",
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "step squash failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        repo.git_output(&["rev-parse", "feature^"]),
        repo.git_output(&["rev-parse", "main"])
    );
    assert_eq!(repo.git_output(&["rev-parse", "feature:sub"]), new_pointer);
    assert_eq!(
        repo.git_output(&PlumbingDiff::Tree.args(&["--name-only", "-r", "main", "feature"])),
        squashed_paths
    );
    // The backup holds the squashed tree on top of the pre-squash tip.
    assert_eq!(
        repo.git_output(&["rev-parse", "refs/wt-backup/feature^{tree}"]),
        repo.git_output(&["rev-parse", "feature^{tree}"])
    );
    assert_eq!(
        repo.git_output(&["rev-parse", "refs/wt-backup/feature^"]),
        pre_squash_tip
    );
}

#[rstest]
fn test_merge_when_default_branch_missing_worktree(repo: TestRepo) {
    // Move primary off default branch so no worktree holds it
    repo.switch_primary_to("develop");

    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "merge", &[], None));
}

#[rstest]
fn test_merge_doesnt_set_receive_deny_current_branch(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;

    // Hostile receive config: this would block a `git push` into a checked-out
    // branch. The merge advances the ref with plumbing, so it neither trips
    // over the setting nor rewrites it.
    repo.run_git(&["config", "receive.denyCurrentBranch", "refuse"]);

    let mut cmd = make_snapshot_cmd(&repo, "merge", &["main"], Some(&feature_wt));
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "Merge should succeed even with receive.denyCurrentBranch=refuse.\n\
         stdout: {}\n\
         stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Check config after merge - should still be "refuse" (not permanently changed)
    let after = repo
        .git_command()
        .args(["config", "receive.denyCurrentBranch"])
        .run()
        .unwrap();
    let after_value = String::from_utf8_lossy(&after.stdout).trim().to_string();

    assert_eq!(
        after_value, "refuse",
        "receive.denyCurrentBranch should not be permanently modified by merge.\n\
         Expected: \"refuse\"\n\
         Got: {:?}",
        after_value
    );
}

#[rstest]
fn test_step_squash_with_no_hooks_flag(mut repo: TestRepo) {
    // Create a feature worktree with multiple commits
    let feature_wt = repo.add_worktree("feature");

    // Add a pre-commit hook so --no-hooks has something to skip
    // Create in feature worktree since worktrees don't share working tree files
    fs::create_dir_all(feature_wt.join(".config")).expect("Failed to create .config");
    fs::write(
        feature_wt.join(".config/wt.toml"),
        "pre-commit = \"echo pre-commit check\"",
    )
    .expect("Failed to write wt.toml");

    // Commit the config as part of first commit to avoid untracked file warnings
    fs::write(feature_wt.join("file1.txt"), "content 1").expect("Failed to write file");
    repo.run_git_in(&feature_wt, &["add", ".config", "file1.txt"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "feat: add file 1"]);

    fs::write(feature_wt.join("file2.txt"), "content 2").expect("Failed to write file");
    repo.run_git_in(&feature_wt, &["add", "file2.txt"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "feat: add file 2"]);

    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(&repo, "step", &[], Some(&feature_wt));
        cmd.arg("squash").args(["--no-hooks"]);
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'squash: combined commits'",
        );
        cmd
    });
}

#[rstest]
fn test_step_squash_auto_staging_warns_about_untracked_files_hidden_by_user_config(
    repo_with_multi_commit_feature: TestRepo,
) {
    let repo = &repo_with_multi_commit_feature;
    let feature_wt = &repo.worktrees["feature"];
    create_untracked_files_hidden_by_user_config(repo, feature_wt);

    let output = repo
        .wt_command()
        .args(["step", "squash", "--no-hooks"])
        .current_dir(feature_wt)
        .env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'squash: include hidden files'",
        )
        .output()
        .unwrap();
    assert_hidden_untracked_auto_staging_warning(&output, "step squash");
}

#[rstest]
fn test_step_squash_with_stage_tracked_flag(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");

    fs::write(feature_wt.join("file1.txt"), "content 1").expect("Failed to write file");
    repo.run_git_in(&feature_wt, &["add", "file1.txt"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "feat: add file 1"]);

    fs::write(feature_wt.join("file2.txt"), "content 2").expect("Failed to write file");
    repo.run_git_in(&feature_wt, &["add", "file2.txt"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "feat: add file 2"]);

    // Add uncommitted tracked changes
    fs::write(feature_wt.join("file1.txt"), "updated content").expect("Failed to write file");

    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(&repo, "step", &[], Some(&feature_wt));
        cmd.arg("squash").args(["--stage=tracked"]);
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'squash: combined commits'",
        );
        cmd
    });
}

#[rstest]
fn test_step_squash_with_both_flags(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");

    // Add a pre-commit hook so --no-hooks has something to skip
    // Create in feature worktree since worktrees don't share working tree files
    fs::create_dir_all(feature_wt.join(".config")).expect("Failed to create .config");
    fs::write(
        feature_wt.join(".config/wt.toml"),
        "pre-commit = \"echo pre-commit check\"",
    )
    .expect("Failed to write wt.toml");

    // Commit the config as part of first commit to avoid untracked file warnings
    fs::write(feature_wt.join("file1.txt"), "content 1").expect("Failed to write file");
    repo.run_git_in(&feature_wt, &["add", ".config", "file1.txt"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "feat: add file 1"]);

    fs::write(feature_wt.join("file2.txt"), "content 2").expect("Failed to write file");
    repo.run_git_in(&feature_wt, &["add", "file2.txt"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "feat: add file 2"]);

    fs::write(feature_wt.join("file1.txt"), "updated content").expect("Failed to write file");

    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(&repo, "step", &[], Some(&feature_wt));
        cmd.arg("squash").args(["--no-hooks", "--stage=tracked"]);
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'squash: combined commits'",
        );
        cmd
    });
}

#[rstest]
fn test_step_squash_no_commits(mut repo: TestRepo) {
    // Test "nothing to squash; no commits ahead" message

    // Create a feature worktree but don't add any commits
    let feature_wt = repo.add_worktree("feature");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["squash"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_step_squash_single_commit(mut repo: TestRepo) {
    // Test "nothing to squash; already a single commit" message

    // Create a feature worktree with exactly one commit
    let feature_wt =
        repo.add_worktree_with_commit("feature", "file1.txt", "content 1", "feat: single commit");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["squash"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_step_commit_with_no_hooks_flag(repo: TestRepo) {
    // Add a pre-commit hook so --no-hooks has something to skip
    fs::create_dir_all(repo.root_path().join(".config")).expect("Failed to create .config");
    fs::write(
        repo.root_path().join(".config/wt.toml"),
        "pre-commit = \"echo pre-commit check\"",
    )
    .expect("Failed to write wt.toml");

    fs::write(repo.root_path().join("file1.txt"), "content 1").expect("Failed to write file");

    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(&repo, "step", &[], None);
        cmd.arg("commit").args(["--no-hooks"]);
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'feat: add file'",
        );
        cmd
    });
}

#[rstest]
fn test_step_commit_auto_staging_warns_about_untracked_files_hidden_by_user_config(repo: TestRepo) {
    create_untracked_files_hidden_by_user_config(&repo, repo.root_path());

    let output = repo
        .wt_command()
        .args(["step", "commit", "--no-hooks"])
        .env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'feat: include hidden files'",
        )
        .output()
        .unwrap();
    assert_hidden_untracked_auto_staging_warning(&output, "step commit");
}

/// Ten paths fill the listing's ten rows. One more lists nine and counts the
/// other two, so the hint never takes the row a single remaining path would
/// have used. `0-generated/` sorts first and holds 300 files, but as a wholly
/// untracked directory it takes one row and leaves the rest of the listing to
/// the paths beside it.
#[rstest]
fn test_step_commit_auto_staging_caps_untracked_listing(
    repo: TestRepo,
    #[values(10, 11)] count: usize,
) {
    let generated = repo.root_path().join("0-generated");
    fs::create_dir(&generated).unwrap();
    for i in 1..=300 {
        fs::write(generated.join(format!("{i:03}.txt")), "").unwrap();
    }
    for i in 1..count {
        fs::write(repo.root_path().join(format!("{i:02}.txt")), "").unwrap();
    }

    let mut cmd = make_snapshot_cmd(&repo, "step", &["commit"], None);
    cmd.env(
        "WORKTRUNK_COMMIT__GENERATION__COMMAND",
        "cat >/dev/null && echo 'feat: add generated files'",
    );
    assert_cmd_snapshot!(
        format!("step_commit_auto_staging_caps_untracked_listing_{count}"),
        cmd
    );
}

#[rstest]
fn test_step_commit_with_stage_tracked_flag(repo: TestRepo) {
    fs::write(repo.root_path().join("tracked.txt"), "initial").expect("Failed to write file");
    repo.commit("add tracked file");

    fs::write(repo.root_path().join("tracked.txt"), "modified").expect("Failed to write file");
    fs::write(
        repo.root_path().join("untracked.txt"),
        "should not be staged",
    )
    .expect("Failed to write file");

    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(&repo, "step", &[], None);
        cmd.arg("commit").args(["--stage=tracked"]);
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'fix: update tracked file'",
        );
        cmd
    });
}

#[rstest]
fn test_step_commit_with_both_flags(repo: TestRepo) {
    // Add a pre-commit hook so --no-hooks has something to skip
    fs::create_dir_all(repo.root_path().join(".config")).expect("Failed to create .config");
    fs::write(
        repo.root_path().join(".config/wt.toml"),
        "pre-commit = \"echo pre-commit check\"",
    )
    .expect("Failed to write wt.toml");

    fs::write(repo.root_path().join("tracked.txt"), "initial").expect("Failed to write file");
    repo.commit("add tracked file");

    fs::write(repo.root_path().join("tracked.txt"), "modified").expect("Failed to write file");

    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(&repo, "step", &[], None);
        cmd.arg("commit").args(["--no-hooks", "--stage=tracked"]);
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'fix: update file'",
        );
        cmd
    });
}

#[rstest]
fn test_step_commit_nothing_to_commit(repo: TestRepo) {
    // No changes made - commit should fail with "nothing to commit"
    // This test doesn't need LLM config since commit fails before generation
    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(&repo, "step", &[], None);
        cmd.arg("commit").args(["--stage=none"]);
        cmd
    });
}

#[rstest]
fn test_step_commit_branch_flag(mut repo: TestRepo) {
    // Create a feature worktree and add a dirty file there
    let feature_wt = repo.add_worktree("feature");
    fs::write(feature_wt.join("feature_file.txt"), "feature content")
        .expect("Failed to write file");

    // Run step commit from the main worktree, targeting the feature branch
    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(&repo, "step", &[], None); // cwd = main worktree
        cmd.arg("commit")
            .args(["--branch", "feature", "--no-hooks"]);
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'feat: add feature file'",
        );
        cmd
    });

    // Verify the commit happened in the feature worktree
    let log_output = {
        let output = repo
            .git_command()
            .args(["log", "--oneline", "-1"])
            .current_dir(&feature_wt)
            .run()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    assert!(
        log_output.contains("feat: add feature file"),
        "Commit should appear in feature worktree, got: {log_output}"
    );
}

#[rstest]
fn test_step_commit_branch_flag_nonexistent(repo: TestRepo) {
    // Try to commit on a branch that has no worktree
    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(&repo, "step", &[], None);
        cmd.arg("commit").args(["--branch", "nonexistent"]);
        cmd
    });
}

#[rstest]
fn test_step_commit_detached_head(mut repo: TestRepo) {
    // Detach HEAD in a worktree, then commit — should work since commit
    // only needs a worktree path, not a branch name.
    let feature_wt = repo.add_worktree("feature");

    // Detach HEAD in the feature worktree
    repo.detach_head_in_worktree("feature");

    // Create a file to commit
    fs::write(feature_wt.join("detached_file.txt"), "detached content")
        .expect("Failed to write file");

    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(&repo, "step", &[], Some(&feature_wt));
        cmd.arg("commit").args(["--no-hooks"]);
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'chore: commit in detached state'",
        );
        cmd
    });

    // Verify the commit actually landed
    let log_output = {
        let output = repo
            .git_command()
            .args(["log", "--oneline", "-1"])
            .current_dir(&feature_wt)
            .run()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    assert!(
        log_output.contains("chore: commit in detached state"),
        "Commit should appear in detached worktree, got: {log_output}"
    );
}

// =============================================================================
// Error message snapshot tests
// =============================================================================

#[rstest]
fn test_merge_error_uncommitted_changes_with_no_commit(mut repo: TestRepo) {
    // Tests the `uncommitted_changes()` error function when using --no-commit with dirty tree
    let repo = &mut repo;

    // Create a feature worktree
    let feature_wt = repo.add_worktree("feature");

    // Make uncommitted changes (dirty working tree)
    fs::write(feature_wt.join("dirty.txt"), "uncommitted content").unwrap();

    // Try to merge with --no-commit - should fail because working tree is dirty
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main", "--no-commit", "--no-remove"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_merge_error_conflicting_changes_in_target(mut repo_with_alternate_primary: TestRepo) {
    // Tests the `conflicting_changes()` error function when target worktree has
    // uncommitted changes that overlap with files being pushed
    let repo = &mut repo_with_alternate_primary;

    // Create a feature worktree and commit a change to shared.txt
    let feature_wt = repo.add_worktree_with_commit(
        "feature",
        "shared.txt",
        "feature content",
        "Add shared.txt on feature",
    );

    // Get the main worktree path (created by repo_with_alternate_primary)
    let main_wt = repo.root_path().parent().unwrap().join("repo.main-wt");

    // Now make uncommitted changes to shared.txt in main worktree
    // This creates a conflict - we're trying to push changes to shared.txt
    // but main has uncommitted changes to the same file
    fs::write(
        main_wt.join("shared.txt"),
        "conflicting uncommitted content",
    )
    .unwrap();

    // Try to merge - should fail because of conflicting uncommitted changes
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main"],
        Some(&feature_wt)
    ));
}

/// A merge the target worktree's state will refuse is refused before the source
/// branch is committed, squashed or rebased.
#[rstest]
fn test_merge_blocked_by_target_leaves_source_alone(mut repo: TestRepo) {
    let main_wt = repo.root_path().to_path_buf();
    let feature_wt = repo.add_worktree_with_commit("feature", "a.txt", "one", "First");
    repo.commit_in_worktree(&feature_wt, "a.txt", "two", "Second");
    fs::write(feature_wt.join("wip.txt"), "feature wip").unwrap();
    // The target has moved on, so merging would also rebase.
    repo.commit_in_worktree(&main_wt, "other.txt", "other", "Advance main");

    let git = |args: &[&str]| {
        let output = repo
            .git_command()
            .args(args.iter().copied())
            .current_dir(&feature_wt)
            .run()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    let state = || {
        (
            git(&["log", "--format=%H"]),
            git(&["status", "--porcelain"]),
        )
    };
    let before = state();
    let refused = |expected: &str| {
        let output = repo
            .wt_command()
            .args(["merge", "--yes"])
            .current_dir(&feature_wt)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr)
            .ansi_strip()
            .into_owned();
        assert!(!output.status.success(), "{stderr}");
        assert!(stderr.contains(expected), "{stderr}");
        assert_eq!(state(), before, "{expected}: {stderr}");
    };

    // A path the branch committed, then one it would only commit during the merge.
    for path in ["a.txt", "wip.txt"] {
        fs::write(main_wt.join(path), "target wip").unwrap();
        refused("conflicting uncommitted changes");
        assert_eq!(
            fs::read_to_string(main_wt.join(path)).unwrap(),
            "target wip"
        );
        fs::remove_file(main_wt.join(path)).unwrap();
    }

    // An operation left open in the target.
    fs::write(
        main_wt.join(".git/CHERRY_PICK_HEAD"),
        repo.git_output(&["rev-parse", "main"]),
    )
    .unwrap();
    refused("a git operation is already in progress");
    fs::remove_file(main_wt.join(".git/CHERRY_PICK_HEAD")).unwrap();

    // Conflicts that `git stash pop` leaves, with no operation open, at a path
    // the branch doesn't touch.
    fs::write(main_wt.join("other.txt"), "stashed").unwrap();
    repo.run_git(&["stash"]);
    fs::write(main_wt.join("other.txt"), "committed").unwrap();
    repo.run_git(&["commit", "-am", "Change other"]);
    repo.git_command().args(["stash", "pop"]).run().unwrap();
    refused("conflicting uncommitted changes");
}

/// Without a rebase, the check compares with the local target, as the merge
/// does: not with its upstream, and not for a branch that isn't on it.
#[rstest]
fn test_merge_no_rebase_checks_local_target(#[from(repo_with_remote)] repo: TestRepo) {
    setup_stale_local_main(&repo);
    fs::write(repo.root_path().join("upstream-2.txt"), "target wip").unwrap();
    let merge = |worktree: &Path| {
        let output = repo
            .wt_command()
            .args(["merge", "main", "--no-rebase", "--yes"])
            .current_dir(worktree)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.success(), stderr)
    };

    let feature = add_feature_worktree(&repo, "main", &[("feature.txt", "Feature")]);
    let behind = repo.root_path().parent().unwrap().join("repo.behind");
    let behind_path = behind.to_str().unwrap();
    repo.run_git(&["worktree", "add", "-b", "behind", behind_path, "main"]);
    repo.commit_in_worktree(&behind, "feature.txt", "behind", "Behind");

    let (merged, stderr) = merge(&feature);
    assert!(merged, "{stderr}");
    fs::write(repo.root_path().join("feature.txt"), "target wip").unwrap();
    let (merged, stderr) = merge(&behind);
    assert!(!merged && stderr.contains("not rebased"), "{stderr}");
}

/// Uncommitted target changes at a path the branch also changed don't block the
/// merge when the target already has the branch's version: rebasing drops it.
#[rstest]
fn test_merge_ignores_target_changes_the_push_would_not_touch(mut repo: TestRepo) {
    let main_wt = repo.root_path().to_path_buf();
    let feature_wt = repo.add_worktree_with_commit("feature", "a.txt", "same", "Add a");
    repo.commit_in_worktree(&feature_wt, "b.txt", "b", "Add b");
    repo.commit_in_worktree(&main_wt, "a.txt", "same", "Add a on main");
    repo.commit_in_worktree(&main_wt, "main-only.txt", "main", "Advance main");
    for path in ["a.txt", "main-only.txt"] {
        fs::write(main_wt.join(path), "target wip").unwrap();
    }

    let output = repo
        .wt_command()
        .args(["merge", "--yes"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(repo.git_output(&["show", "main:b.txt"]), "b");
    for path in ["a.txt", "main-only.txt"] {
        assert_eq!(
            fs::read_to_string(main_wt.join(path)).unwrap(),
            "target wip"
        );
    }
}

/// With both a rebase conflict and target changes ahead, the merge reports the
/// conflict, which stashing the target's changes wouldn't resolve.
#[rstest]
fn test_merge_reports_conflict_with_dirty_target(mut repo: TestRepo) {
    let main_wt = repo.root_path().to_path_buf();
    let feature_wt = repo.add_worktree_with_commit("feature", "a.txt", "feature", "Add a");
    repo.commit_in_worktree(&main_wt, "a.txt", "main", "Add a on main");
    fs::write(main_wt.join("a.txt"), "target wip").unwrap();

    let output = repo
        .wt_command()
        .args(["merge", "--yes"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("incomplete"), "{stderr}");
}

/// The branch is rebased onto the target's upstream when the local target lags
/// it, so changes at a path only the upstream advanced block the merge too.
#[rstest]
fn test_merge_checks_target_changes_against_upstream(#[from(repo_with_remote)] repo: TestRepo) {
    setup_stale_local_main(&repo);
    let feature_wt = add_feature_worktree(&repo, "origin/main~1", &[("feature.txt", "Feature")]);
    let before = repo.git_output(&["rev-parse", "feature"]);
    fs::write(repo.root_path().join("upstream-2.txt"), "target wip").unwrap();

    let output = repo
        .wt_command()
        .args(["merge", "main", "--yes"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("conflicting uncommitted changes") && stderr.contains("upstream-2.txt"),
        "{stderr}"
    );
    assert_eq!(repo.git_output(&["rev-parse", "feature"]), before);
}

// =============================================================================
// --show-prompt tests
// =============================================================================

#[rstest]
fn test_step_commit_show_prompt(repo: TestRepo) {
    // Create some staged changes so there's a diff to include in the prompt
    fs::write(repo.root_path().join("new_file.txt"), "new content").expect("Failed to write file");
    repo.git_command()
        .args(["add", "new_file.txt"])
        .run()
        .expect("git add failed");

    // The prompt should be written to stdout
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["commit", "--show-prompt"],
        None
    ));
}

/// The staged diff hides intent-to-add entries and pairs renames, as
/// `git diff --cached` does, so the fallback message names only what the
/// commit records.
#[rstest]
fn test_step_commit_fallback_message_names_recorded_changes(repo: TestRepo) {
    fs::write(repo.root_path().join("old.txt"), "content\n").unwrap();
    repo.run_git(&["add", "old.txt"]);
    repo.run_git(&["commit", "--message", "Add old.txt"]);
    repo.run_git(&["mv", "old.txt", "new.txt"]);
    fs::write(repo.root_path().join("notes.txt"), "").unwrap();
    repo.run_git(&["add", "--intent-to-add", "notes.txt"]);

    let output = make_snapshot_cmd(
        &repo,
        "step",
        &["commit", "--stage=none", "--no-hooks"],
        None,
    )
    .output()
    .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        repo.git_output(&["log", "--max-count=1", "--format=%s"]),
        "Changes to new.txt"
    );
}

/// A staged diff on an unborn branch compares against the empty tree, whose
/// id depends on the repository's object format.
#[test]
fn test_step_commit_first_commit_in_sha256_repo() {
    let repo = TestRepo::init_repo(&[
        "init",
        "--quiet",
        "--initial-branch=main",
        "--object-format=sha256",
    ]);
    fs::write(repo.root_path().join("first.txt"), "first\n").unwrap();
    repo.run_git(&["add", "first.txt"]);

    let output = make_snapshot_cmd(&repo, "step", &["commit", "--no-hooks"], None)
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        repo.git_output(&["log", "--max-count=1", "--format=%s"]),
        "Changes to first.txt"
    );
}

/// The squash commits the index, so its prompt must describe the working-tree
/// changes folded in alongside the commits, and each preview must span what its
/// own run would commit.
///
/// The prompt used to diff `merge_base..HEAD`, which named only the commits —
/// so `wt merge` on a dirty worktree generated a message about the branch's
/// older commits and said nothing about the work it had just staged into the
/// same commit. `--dry-run` inherits that duty: it stages into a temp index the
/// way a real run stages the real one, where `--show-prompt` deliberately shows
/// only what is already staged.
#[rstest]
fn test_squash_prompt_covers_what_its_run_would_commit(repo_with_multi_commit_feature: TestRepo) {
    let repo = repo_with_multi_commit_feature;
    let feature_wt = repo.worktree_path("feature");
    fs::write(feature_wt.join("staged.txt"), "staged content\n").unwrap();
    repo.git_command()
        .args(["add", "staged.txt"])
        .current_dir(feature_wt)
        .run()
        .unwrap();
    fs::write(feature_wt.join("unstaged.txt"), "unstaged content\n").unwrap();

    let prompt_of = |args: &[&str]| {
        let output = make_snapshot_cmd(&repo, "step", args, Some(feature_wt))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };

    let shown = prompt_of(&["squash", "--show-prompt"]);
    assert!(
        shown.contains("staged.txt"),
        "--show-prompt covers the staged change: {shown}"
    );
    for committed in ["file1.txt", "file2.txt"] {
        assert!(
            shown.contains(committed),
            "--show-prompt still covers {committed}: {shown}"
        );
    }
    assert!(
        !shown.contains("unstaged.txt"),
        "--show-prompt shows what is already staged, and nothing else: {shown}"
    );

    let dry = prompt_of(&["squash", "--dry-run"]);
    assert!(
        dry.contains("unstaged.txt") && dry.contains("staged.txt"),
        "--dry-run covers everything a real squash would stage: {dry}"
    );
}

/// The commit and squash prompts split git's diff into per-file sections, so
/// the user's diff display settings must not change what the LLM receives.
///
/// The prompt is captured from the generation command's stdin rather than from
/// `--show-prompt`'s stdout, which is where the `color.ui` case has to be read:
/// `.output()` pipes stdout, anstream strips ANSI on a pipe, and the two runs
/// then agree byte for byte whether or not the diff is colored. Reading the
/// bytes `wt` actually hands the command is the only place the difference
/// survives. `--dry-run` stages into a temp index, so neither run mutates the
/// repository the other reads.
#[rstest]
fn test_generation_prompt_ignores_diff_display_config(repo_with_multi_commit_feature: TestRepo) {
    let repo = repo_with_multi_commit_feature;
    let feature_wt = repo.worktree_path("feature").to_path_buf();
    fs::write(feature_wt.join("staged.txt"), "staged content\n").unwrap();
    repo.git_command()
        .args(["add", "staged.txt"])
        .current_dir(&feature_wt)
        .run()
        .unwrap();

    // Captures live under `.git/`, which no diff `wt` builds ever reads.
    let capture_dir = repo.root_path().join(".git");
    let capture_for = |label: &str, step: &str| capture_dir.join(format!("prompt-{label}-{step}"));

    // One config write per step, each pointing `commit.generation.command` at
    // that step's own capture path, so the two prompts can't overwrite each
    // other.
    let prompts = |label: &str| {
        for step in ["commit", "squash"] {
            let target = capture_for(label, step);
            let target = target.to_slash_lossy().replace('\\', r"\\");
            assert!(
                !target.contains('\''),
                "capture path must not contain single quotes: {target}"
            );
            repo.write_test_config(&format!(
                "\n[commit.generation]\ncommand = \"cat > '{target}'; echo summary\"\n"
            ));
            let output = make_snapshot_cmd(
                &repo,
                "step",
                &[step, "--dry-run", "--yes"],
                Some(&feature_wt),
            )
            .output()
            .unwrap();
            assert!(
                output.status.success(),
                "{step} --dry-run failed: {output:?}"
            );
        }
        ["commit", "squash"].map(|step| fs::read(capture_for(label, step)).unwrap())
    };

    let default_prompts = prompts("default");
    assert!(
        !default_prompts[0].is_empty() && !default_prompts[1].is_empty(),
        "the generation command must have received a prompt to compare"
    );

    for (key, value) in [
        ("color.ui", "always"),
        ("diff.external", "echo"),
        ("diff.noprefix", "true"),
    ] {
        repo.run_git(&["config", key, value]);
    }

    let configured_prompts = prompts("configured");
    for (step, prompt) in ["commit", "squash"].iter().zip(&configured_prompts) {
        assert!(
            !prompt.contains(&0x1b),
            "under `color.ui = always` the {step} prompt must carry no escape bytes"
        );
    }
    assert_eq!(configured_prompts, default_prompts);
}

#[rstest]
fn test_step_commit_show_prompt_no_staged_changes(repo: TestRepo) {
    // No staged changes - should still output the prompt (with empty diff)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["commit", "--show-prompt"],
        None
    ));
}

#[rstest]
fn test_step_squash_show_prompt(repo_with_multi_commit_feature: TestRepo) {
    let repo = repo_with_multi_commit_feature;

    // Get the feature worktree path
    let feature_wt = repo.worktree_path("feature");

    // Should output the squash prompt with commits and diff
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["squash", "--show-prompt"],
        Some(feature_wt)
    ));
}

#[rstest]
fn test_step_squash_show_prompt_custom_template_renders_commit_details(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");

    repo.commit_in_worktree(
        &feature_wt,
        "empty_body.txt",
        "empty body change\n",
        "Add empty-body change",
    );

    let commit_with_body = |file: &str, content: &str, subject: &str, body: &str| {
        let message = format!("{subject}\n\n{body}");
        repo.commit_in_worktree(&feature_wt, file, content, &message);
    };
    commit_with_body(
        "with_body.txt",
        "body change\n",
        "Describe body",
        "Body line",
    );
    commit_with_body(
        "multiline_body.txt",
        "multiline body change\n",
        "Describe multiline body",
        "First body line\nSecond body line\n\nThird body line",
    );
    commit_with_body(
        "multiline_body.txt",
        "multiline body next change\n",
        "Describe multiline body",
        "- First line\n- Second line",
    );
    commit_with_body(
        "trailer_body.txt",
        "trailer body change\n",
        "Keep trailer-like text",
        "Implements the workflow.\n\nRefs: #123",
    );

    let worktrunk_config = r#"
[commit.generation]
squash-template = """
Combine these {{ commit_details | length }} commits into one message:
{% for c in commit_details -%}
- {{ c.subject }}
{% if c.body -%}
{{ c.body | trim | indent(2, true) }}
{% endif -%}
{% endfor %}
<diff>
{{ git_diff_stat -}}
</diff>
"""
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["squash", "--show-prompt"],
        Some(&feature_wt),
    ));
}

/// Each `commit_details` element renders as its subject when printed bare, so a
/// template iterating the list and printing the loop variable directly produces
/// the same output as the old `commits` list of strings. This is what makes the
/// `commits` → `commit_details` migration a mechanical rename (see #2984).
#[rstest]
fn test_step_squash_show_prompt_commit_details_renders_subject_bare(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");

    repo.commit_in_worktree(&feature_wt, "a.txt", "a\n", "Add a");
    repo.commit_in_worktree(&feature_wt, "b.txt", "b\n", "Add b");

    let worktrunk_config = r#"
[commit.generation]
squash-template = """
<subjects>
{% for c in commit_details %}- {{ c }}
{% endfor -%}
</subjects>"""
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["squash", "--show-prompt"],
        Some(&feature_wt),
    ));
}

/// `{{ repo }}` in the commit and squash prompts is the repository's name, as
/// it is for hooks and the worktree-path template, not the name of whichever
/// worktree the command runs in. The prompts used to read the current
/// worktree's folder, so from a linked worktree at `repo.feature` they said
/// `repo.feature` where a hook in the same worktree said `repo`.
#[rstest]
fn test_prompt_repo_names_the_repository_from_a_linked_worktree(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");
    repo.commit_in_worktree(&feature_wt, "a.txt", "a\n", "Add a");
    repo.commit_in_worktree(&feature_wt, "b.txt", "b\n", "Add b");
    fs::write(feature_wt.join("staged.txt"), "staged\n").unwrap();
    repo.git_command()
        .args(["add", "staged.txt"])
        .current_dir(&feature_wt)
        .run()
        .unwrap();

    let repo_name = repo.root_path().file_name().unwrap().to_str().unwrap();
    let worktree_name = feature_wt.file_name().unwrap().to_str().unwrap();
    assert_ne!(repo_name, worktree_name);

    // Captures live under `.git/`, which no diff `wt` builds ever reads.
    let capture = repo.root_path().join(".git").join("squash-prompt");
    let target = capture.to_slash_lossy().replace('\\', r"\\");
    repo.write_test_config(&format!(
        r#"
[commit.generation]
command = "cat > '{target}'; echo summary"
template = "repo={{{{ repo }}}}"
squash-template = "repo={{{{ repo }}}}"
"#
    ));

    let expected = format!("repo={repo_name}");
    for args in [
        &["commit", "--show-prompt"][..],
        &["squash", "--show-prompt"],
        &["squash", "--dry-run", "--yes"],
    ] {
        let output = make_snapshot_cmd(&repo, "step", args, Some(&feature_wt))
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        let prompt = String::from_utf8(output.stdout).unwrap();
        assert!(
            prompt.lines().any(|line| line == expected),
            "{args:?}: {prompt}"
        );
    }

    // A real squash renders the prompt in `handle_squash_in`, separately from
    // the previews above.
    let output = make_snapshot_cmd(
        &repo,
        "step",
        &["squash", "--yes", "--no-hooks"],
        Some(&feature_wt),
    )
    .output()
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read_to_string(&capture).unwrap().trim(), expected);
}

/// A custom squash template that references the retired `commits` variable
/// still renders, even though the prompt renderer no longer supplies that name:
/// the config-deprecation layer rewrites it to `commit_details` on load, warns
/// that it is replaced, and points at `wt config update` to write the rename
/// into the file (see #2984 and `RETIRED_VARS`). The rename is mechanical
/// because each `commit_details` element renders as its subject when printed
/// bare — which is why the rendered count below is the real commit count and
/// not the zero an undefined variable would produce.
#[rstest]
fn test_step_squash_show_prompt_deprecated_commits_warns(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");

    repo.commit_in_worktree(&feature_wt, "a.txt", "a\n", "Add a");
    repo.commit_in_worktree(&feature_wt, "b.txt", "b\n", "Add b");

    let worktrunk_config = r#"
[commit.generation]
squash-template = "Squashing {{ commits | length }} commits from {{ branch }}"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["squash", "--show-prompt"],
        Some(&feature_wt),
    ));
}

// =============================================================================
// --dry-run tests
// =============================================================================

/// A misspelled variable stops the commit, rather than leaving the LLM to
/// describe a prompt without the diff.
#[rstest]
#[case::template("template = \"Describe: {{ gitdiff }}\"")]
#[case::append("template-append = \"On {{ brnch }}\"")]
fn test_step_commit_template_typo(repo: TestRepo, #[case] setting: &str) {
    repo.write_test_config(&format!(
        "[commit.generation]\ncommand = \"cat >/dev/null; echo done\"\n{setting}\n"
    ));
    let head = repo.git_output(&["rev-parse", "HEAD"]);
    fs::write(repo.root_path().join("new.txt"), "content").unwrap();

    let output = repo.wt_command().args(["step", "commit"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert_eq!(repo.git_output(&["rev-parse", "HEAD"]), head);
    let error = stderr.split_once('✗').unwrap().1;
    let expected = if setting.starts_with("template =") {
        " Failed to expand commit.generation.template: undefined variable gitdiff @ line 1
  Describe: {{ gitdiff }}
↳ Did you mean git_diff?
↳ Available variables: branch, commit_details, git_diff, git_diff_stat, project_guidance, recent_commits, repo, target_branch, user_guidance
"
    } else {
        " Failed to expand commit.generation.template-append: undefined variable brnch @ line 1
  On {{ brnch }}
↳ Did you mean branch?
↳ Available variables: branch, commit_details, git_diff, git_diff_stat, project_guidance, recent_commits, repo, target_branch, user_guidance
"
    };
    assert_eq!(error, expected);
}

#[rstest]
fn test_step_commit_dry_run(repo: TestRepo) {
    // Stage a change so the prompt has a diff to describe
    fs::write(repo.root_path().join("new_file.txt"), "new content").expect("Failed to write file");
    repo.git_command()
        .args(["add", "new_file.txt"])
        .run()
        .expect("git add failed");

    // Stub the LLM with a command that consumes stdin and prints a fixed message
    let worktrunk_config = r#"
[commit.generation]
command = "cat >/dev/null && echo 'feat: add new_file'"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    // PROMPT/COMMAND/MESSAGE sections render to stdout; nothing is committed.
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["commit", "--dry-run"],
        None
    ));

    // Confirm no commit was created — HEAD must still be the fixture's initial commit.
    let log = repo
        .git_command()
        .args(["log", "--oneline"])
        .run()
        .expect("git log failed");
    let log_text = String::from_utf8(log.stdout).unwrap();
    assert_eq!(
        log_text.lines().count(),
        1,
        "--dry-run must not create a commit; got log:\n{log_text}"
    );
}

/// `--dry-run` should mirror `--stage` against a temp index so the prompt reflects what a
/// real run would send the LLM — including untracked files that aren't yet in the index.
#[rstest]
fn test_step_commit_dry_run_stages_untracked(repo: TestRepo) {
    // Untracked, never `git add`'d. Default --stage=all would pick this up at commit time.
    fs::write(repo.root_path().join("untracked.txt"), "untracked content")
        .expect("Failed to write file");

    let worktrunk_config = r#"
[commit.generation]
command = "cat >/dev/null && echo 'feat: add untracked'"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    let output = make_snapshot_cmd(&repo, "step", &["commit", "--dry-run"], None)
        // The temporary index is created inside the worktree being staged.
        .env("TMPDIR", repo.root_path())
        .output()
        .expect("wt step commit --dry-run failed");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("untracked.txt"),
        "--dry-run with default --stage=all should include untracked files in the prompt; \
         got stdout:\n{stdout}"
    );
    assert!(
        !stdout.contains("worktrunk-temp-index-"),
        "--dry-run must exclude its temporary index artifacts; got stdout:\n{stdout}"
    );

    // The user's real index must not have absorbed the untracked file.
    let status = repo
        .git_command()
        .args(["status", "--porcelain"])
        .run()
        .expect("git status failed");
    let status_text = String::from_utf8(status.stdout).unwrap();
    assert!(
        status_text.contains("?? untracked.txt"),
        "untracked.txt should remain untracked after --dry-run; got status:\n{status_text}"
    );
}

/// `--stage=none` overrides the default — `--dry-run` should respect the override and
/// preview against only what's already in the index, ignoring untracked changes.
#[rstest]
fn test_step_commit_dry_run_stage_none(repo: TestRepo) {
    fs::write(repo.root_path().join("untracked.txt"), "untracked content")
        .expect("Failed to write file");

    let worktrunk_config = r#"
[commit.generation]
command = "cat >/dev/null && echo 'fallback'"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    let output = make_snapshot_cmd(
        &repo,
        "step",
        &["commit", "--dry-run", "--stage=none"],
        None,
    )
    .output()
    .expect("wt step commit --dry-run --stage=none failed");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success() && stdout.contains("<diff>"),
        "--dry-run should print the prompt; got status {:?}, stderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !stdout.contains("untracked.txt"),
        "--stage=none should skip untracked files in the dry-run prompt; got stdout:\n{stdout}"
    );
}

/// `--stage=tracked` should mirror `git add -u` against the temp index — modifications
/// to tracked files appear in the prompt, but untracked files do not.
#[rstest]
fn test_step_commit_dry_run_stage_tracked(repo: TestRepo) {
    // Create and commit a tracked file first
    fs::write(repo.root_path().join("tracked.txt"), "original").expect("Failed to write");
    repo.git_command()
        .args(["add", "tracked.txt"])
        .run()
        .expect("git add failed");
    repo.git_command()
        .args(["commit", "-m", "add tracked"])
        .run()
        .expect("git commit failed");

    // Modify the tracked file (unstaged) and create a new untracked file. The new
    // content must differ in size from "original" — otherwise `git add -u` against
    // the dry-run temp index can race on mtime and treat the file as unchanged
    // (same-size + same-second mtime → no DATA_CHANGED, no MTIME_CHANGED).
    fs::write(repo.root_path().join("tracked.txt"), "modified content").expect("Failed to write");
    fs::write(repo.root_path().join("untracked.txt"), "new").expect("Failed to write");

    let worktrunk_config = r#"
[commit.generation]
command = "cat >/dev/null && echo 'feat: tweak'"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    let output = make_snapshot_cmd(
        &repo,
        "step",
        &["commit", "--dry-run", "--stage=tracked"],
        None,
    )
    .output()
    .expect("wt step commit --dry-run --stage=tracked failed");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("tracked.txt") && stdout.contains("modified"),
        "--stage=tracked should include modified tracked files; got stdout:\n{stdout}"
    );
    assert!(
        !stdout.contains("untracked.txt"),
        "--stage=tracked should skip untracked files; got stdout:\n{stdout}"
    );
}

/// `--dry-run` without an LLM configured falls back to the deterministic message
/// generator and prints `(LLM not configured — using built-in fallback)` for COMMAND.
#[rstest]
fn test_step_commit_dry_run_no_llm_configured(repo: TestRepo) {
    fs::write(repo.root_path().join("new.txt"), "x").expect("Failed to write");
    repo.git_command()
        .args(["add", "new.txt"])
        .run()
        .expect("git add failed");
    // Empty config: no [commit.generation] section.
    fs::write(repo.test_config_path(), "").unwrap();

    let output = make_snapshot_cmd(&repo, "step", &["commit", "--dry-run"], None)
        .output()
        .expect("wt step commit --dry-run failed");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("LLM not configured"),
        "fallback notice should appear in the COMMAND section; got stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("Changes to new.txt"),
        "fallback message generator should describe the staged file; got stdout:\n{stdout}"
    );
}

#[rstest]
fn test_step_squash_dry_run(repo_with_multi_commit_feature: TestRepo) {
    let repo = repo_with_multi_commit_feature;
    let feature_wt = repo.worktree_path("feature");

    let worktrunk_config = r#"
[commit.generation]
command = "cat >/dev/null && echo 'feat: combined feature work'"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["squash", "--dry-run"],
        Some(feature_wt)
    ));

    // The feature branch must still have its multiple commits — squash didn't run.
    // Use the repo's isolated git_command (test GIT_CONFIG_GLOBAL, LC_ALL=C)
    // rather than a bare `git` spawn that would inherit the host's gitconfig.
    let log = repo
        .git_command()
        .args(["log", "--oneline"])
        .current_dir(feature_wt)
        .run()
        .expect("git log failed");
    let log_text = String::from_utf8(log.stdout).unwrap();
    assert!(
        log_text.lines().count() > 1,
        "--dry-run must not squash; got log:\n{log_text}"
    );
}

/// `--dry-run` mirrors `--stage` against a temp index by running `git add` with
/// `GIT_INDEX_FILE` pointed at the copy. If that `git add` exits non-zero, the
/// error must propagate (not silently feed an empty diff to the LLM). We
/// reproduce a non-zero exit by replacing `.git/index` with garbage — the temp
/// copy succeeds, but the all-files `git add` rejects the corrupt index.
#[rstest]
fn test_step_commit_dry_run_propagates_git_add_failure(repo: TestRepo) {
    fs::write(repo.root_path().join("new.txt"), "x").expect("Failed to write file");

    let index_path = repo.root_path().join(".git").join("index");
    fs::write(&index_path, b"not-a-valid-git-index").expect("Failed to corrupt index");

    let output = make_snapshot_cmd(&repo, "step", &["commit", "--dry-run"], None)
        .output()
        .expect("wt step commit --dry-run failed to spawn");
    assert!(
        !output.status.success(),
        "expected non-zero exit when git add fails; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("git add -A failed"),
        "expected the failing git add command; got stderr:\n{stderr}"
    );
}

/// Regression: `--dry-run` must tolerate a missing `<gitdir>/index`. The
/// temp-index copy used to error with ENOENT (`Failed to copy index file`)
/// when the real index was absent; the fix mirrors git's own behaviour and
/// treats a missing index as empty, letting `git add` populate a fresh
/// temp index.
#[rstest]
fn test_step_commit_dry_run_tolerates_missing_index(repo: TestRepo) {
    fs::write(repo.root_path().join("new.txt"), "x").expect("Failed to write file");

    let index_path = repo.root_path().join(".git").join("index");
    fs::remove_file(&index_path).expect("Failed to remove index");

    let worktrunk_config = r#"
[commit.generation]
command = "cat >/dev/null && echo 'feat: missing-index'"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    let output = make_snapshot_cmd(&repo, "step", &["commit", "--dry-run"], None)
        .output()
        .expect("wt step commit --dry-run failed to spawn");
    assert!(
        output.status.success(),
        "missing index must not fail --dry-run; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("Failed to copy index file"),
        "missing index must not surface as a copy error; got stderr:\n{stderr}"
    );

    // Real index must remain absent — dry-run must not resurrect it.
    assert!(
        !index_path.exists(),
        "wt step commit --dry-run must not write the real index"
    );
}

/// `wt step squash --show-prompt` propagates template errors from
/// `SquashInputs::prompt`. A malformed jinja template must surface the failure
/// rather than producing an empty prompt.
#[rstest]
fn test_step_squash_show_prompt_malformed_template(repo_with_multi_commit_feature: TestRepo) {
    let repo = repo_with_multi_commit_feature;
    let feature_wt = repo.worktree_path("feature");

    let worktrunk_config = r#"
[commit.generation]
squash-template = "{% if commits"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    let output = make_snapshot_cmd(
        &repo,
        "step",
        &["squash", "--show-prompt"],
        Some(feature_wt),
    )
    .output()
    .expect("wt step squash --show-prompt failed to spawn");
    assert!(
        !output.status.success(),
        "expected non-zero exit on malformed template; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

/// `wt step squash --dry-run` propagates LLM-command failures from
/// `SquashInputs::generate_message`. The prompt renders fine, but a non-zero exit
/// from the configured command must be surfaced rather than swallowed.
#[rstest]
fn test_step_squash_dry_run_llm_failure(repo_with_multi_commit_feature: TestRepo) {
    let repo = repo_with_multi_commit_feature;
    let feature_wt = repo.worktree_path("feature");

    // `cat >/dev/null` consumes stdin first to avoid a broken-pipe race; the
    // command then exits non-zero so `generate_message` bubbles the failure up.
    let worktrunk_config = r#"
[commit.generation]
command = "cat >/dev/null; echo 'simulated LLM failure' >&2 && exit 1"
"#;
    fs::write(repo.test_config_path(), worktrunk_config).unwrap();

    let output = make_snapshot_cmd(&repo, "step", &["squash", "--dry-run"], Some(feature_wt))
        .output()
        .expect("wt step squash --dry-run failed to spawn");
    assert!(
        !output.status.success(),
        "expected non-zero exit when LLM command fails; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

// =============================================================================
// --branch (commit another worktree) tests
// =============================================================================

/// `wt step commit --branch <b>` commits `<b>`'s worktree, so every prompt
/// input must come from there. Reading the diff from the invoking worktree —
/// clean, since the changes are in `<b>` — sent the generator an empty
/// `<diff>`, and the model's "I don't see any staged changes" reply became the
/// commit message over a full set of files.
#[rstest]
fn test_step_commit_branch_prompt_reads_target_worktree(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");

    // The work is in the feature worktree only; the invoking worktree stays clean.
    fs::write(feature_wt.join("feature_only.txt"), "line one\nline two\n").unwrap();

    // The mock generator saves its prompt outside both worktrees, so `--stage=all`
    // can't sweep the capture into the commit under test.
    let captured = repo.home_path().join("captured-prompt.txt");
    repo.write_test_config(&format!(
        r#"
[commit.generation]
command = "cat > {} && echo 'feat: mock message'"
"#,
        captured.to_slash_lossy()
    ));

    let output = repo
        .wt_command()
        .args(["step", "commit", "--branch", "feature", "--no-hooks"])
        .output()
        .expect("wt step commit --branch failed to spawn");
    assert!(
        output.status.success(),
        "commit failed; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr),
    );

    let prompt = fs::read_to_string(&captured).expect("generator received no prompt");
    assert!(
        prompt.contains("feature_only.txt") && prompt.contains("+line one"),
        "the prompt must carry the target worktree's staged diff; got:\n{prompt}"
    );
    assert!(
        prompt.contains("Branch: feature"),
        "the prompt must name the committed branch; got:\n{prompt}"
    );

    // The generated message landed on the commit the prompt described.
    let message = repo
        .git_command()
        .args(["log", "-1", "--format=%s"])
        .current_dir(&feature_wt)
        .run()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&message.stdout).trim(),
        "feat: mock message"
    );
}

/// `--show-prompt` previews what a real run would send, so `--branch` selects
/// the previewed worktree exactly as it selects the committed one.
#[rstest]
fn test_step_commit_show_prompt_branch_previews_target_worktree(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");

    // --show-prompt previews the existing index, so stage in the target worktree.
    fs::write(feature_wt.join("feature_only.txt"), "line one\n").unwrap();
    repo.run_git_in(&feature_wt, &["add", "feature_only.txt"]);

    let output = make_snapshot_cmd(
        &repo,
        "step",
        &["commit", "--show-prompt", "--branch", "feature"],
        None,
    )
    .output()
    .expect("wt step commit --show-prompt --branch failed to spawn");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("feature_only.txt") && stdout.contains("Branch: feature"),
        "the preview must describe the target worktree; got:\n{stdout}"
    );
}

/// Run from a Git hook or a `!wt` alias, `wt` inherits `GIT_DIR` and
/// `GIT_INDEX_FILE` naming the invoking worktree. The staged diff of the
/// `--branch` worktree must still read that worktree's index and HEAD.
#[rstest]
fn test_step_commit_show_prompt_branch_ignores_inherited_git_context(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");
    fs::write(feature_wt.join("feature_only.txt"), "line one\n").unwrap();
    repo.run_git_in(&feature_wt, &["add", "feature_only.txt"]);
    fs::write(repo.root_path().join("caller_only.txt"), "caller\n").unwrap();
    repo.run_git(&["add", "caller_only.txt"]);

    let git_dir = repo.root_path().join(".git");
    let output = make_snapshot_cmd(
        &repo,
        "step",
        &["commit", "--show-prompt", "--branch", "feature"],
        None,
    )
    .env("GIT_DIR", &git_dir)
    .env("GIT_WORK_TREE", repo.root_path())
    .env("GIT_INDEX_FILE", git_dir.join("index"))
    .output()
    .expect("wt step commit --show-prompt --branch failed to spawn");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(
        stdout.contains("feature_only.txt") && !stdout.contains("caller_only.txt"),
        "the preview must diff the target worktree's index; got:\n{stdout}"
    );
}

// =============================================================================
// step rebase tests
// =============================================================================

///
/// When a branch has merged main into it, the merge-base equals main's HEAD,
/// but there are still commits that need rebasing to linearize the history.
/// This test verifies that we don't incorrectly report "Already up-to-date".
#[rstest]
fn test_step_rebase_with_merge_commit(mut repo: TestRepo) {
    // Create a feature worktree with a commit
    let feature_wt = repo.add_worktree_with_commit(
        "feature-with-merge",
        "feature.txt",
        "feature content",
        "Add feature",
    );

    // Advance main with a new commit
    fs::write(repo.root_path().join("main-update.txt"), "main content").unwrap();
    repo.run_git(&["add", "main-update.txt"]);
    repo.run_git(&["commit", "-m", "Update main"]);

    // Merge main INTO the feature branch (creating a merge commit)
    let output = repo
        .git_command()
        .current_dir(&feature_wt)
        .args(["merge", "main", "-m", "Merge main into feature"])
        .run()
        .unwrap();
    assert!(
        output.status.success(),
        "git merge failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Now step rebase should linearize the history (not report "Already up-to-date")
    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(&repo, "step", &[], Some(&feature_wt));
        cmd.arg("rebase").args(["main"]);
        cmd
    });
}

/// Test `wt step rebase` when the feature branch is already up to date with main.
///
/// This should show "Already up to date with main" message.
#[rstest]
fn test_step_rebase_already_up_to_date(mut repo: TestRepo) {
    // Create a feature worktree but don't advance main (feature is based on main's HEAD)
    let feature_wt = repo.add_worktree("feature");

    // Run `wt step rebase` - should show "Already up to date with main"
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["rebase"],
        Some(&feature_wt)
    ));
}

/// Give `feature` and main conflicting edits to the same path, so replaying
/// either onto the other stops. Both branches add the path, so it is an add/add
/// conflict on the first pick.
fn feature_conflicting_with_main(repo: &mut TestRepo) -> PathBuf {
    let feature_wt = repo.add_worktree("feature");
    repo.commit_in_worktree(&feature_wt, "conflict.txt", "feature\n", "Feature edit");
    fs::write(repo.root_path().join("conflict.txt"), "main\n").unwrap();
    repo.run_git(&["add", "conflict.txt"]);
    repo.run_git(&["commit", "-m", "Main edit"]);

    feature_wt
}

/// A worktree's own git dir, where git records in-progress operation state.
fn worktree_git_dir(repo: &TestRepo, worktree: &Path) -> PathBuf {
    let output = repo
        .git_command()
        .current_dir(worktree)
        .args(["rev-parse", "--absolute-git-dir"])
        .run()
        .unwrap();
    PathBuf::from(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Leave `feature` stopped partway through a conflicted rebase onto main, which
/// detaches HEAD.
fn stop_feature_mid_rebase(repo: &mut TestRepo) -> PathBuf {
    let feature_wt = feature_conflicting_with_main(repo);

    let rebase = repo
        .git_command()
        .current_dir(&feature_wt)
        .args(["rebase", "main"])
        .run()
        .unwrap();
    assert!(
        !rebase.status.success(),
        "rebase should have stopped on the conflict"
    );
    assert!(
        worktree_git_dir(repo, &feature_wt)
            .join("rebase-merge")
            .exists(),
        "rebase state should be on disk"
    );

    feature_wt
}

/// Leave `feature` stopped in a conflicted merge, which keeps HEAD on the branch.
fn stop_feature_mid_merge(repo: &mut TestRepo) -> PathBuf {
    let feature_wt = feature_conflicting_with_main(repo);

    let merge = repo
        .git_command()
        .current_dir(&feature_wt)
        .args(["merge", "main"])
        .run()
        .unwrap();
    assert!(
        !merge.status.success(),
        "merge should have stopped on the conflict"
    );
    assert!(
        worktree_git_dir(repo, &feature_wt)
            .join("MERGE_HEAD")
            .exists(),
        "merge state should be on disk"
    );

    feature_wt
}

/// Git says how to go on when it stops at a conflict, but not when a signal ends
/// it partway, so wt names the way out of the rebase left in progress.
#[rstest]
#[cfg(unix)]
fn test_step_rebase_killed_partway(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let feature_wt = feature_conflicting_with_main(&mut repo);
    // Git runs this hook after moving onto the target, before the first pick.
    let hooks = repo.home_path().join("git-hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    fs::write(&hook, "#!/bin/sh\nkill -KILL $PPID\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    repo.run_git(&["config", "core.hooksPath", hooks.to_str().unwrap()]);

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["rebase", "main"],
        Some(&feature_wt)
    ));
}

/// Mid-rebase, HEAD is detached on a linear extension of the target, so the
/// ancestry check alone reads as up to date. `wt step rebase` has to refuse
/// rather than report success over a tree that still holds conflict markers.
#[rstest]
fn test_step_rebase_refuses_mid_rebase(mut repo: TestRepo) {
    let feature_wt = stop_feature_mid_rebase(&mut repo);

    assert_cmd_snapshot!(
        "step_rebase_refuses_mid_rebase",
        make_snapshot_cmd(&repo, "step", &["rebase", "main"], Some(&feature_wt))
    );
}

/// From the same state `wt merge` names the open rebase instead of blaming the
/// detached HEAD, whose `git switch` hint would abandon the rebase rather than
/// finish it.
#[rstest]
fn test_merge_refuses_mid_rebase(mut repo: TestRepo) {
    let feature_wt = stop_feature_mid_rebase(&mut repo);

    assert_cmd_snapshot!(
        "merge_refuses_mid_rebase",
        make_snapshot_cmd(&repo, "merge", &[], Some(&feature_wt))
    );
}

/// The gate covers every operation git can leave open, not just rebase. A
/// conflicted merge keeps HEAD on the branch, so the detached-HEAD check waves
/// it through and `wt merge` would otherwise try to commit the conflict markers.
#[rstest]
fn test_merge_refuses_mid_merge(mut repo: TestRepo) {
    let feature_wt = stop_feature_mid_merge(&mut repo);

    assert_cmd_snapshot!(
        "merge_refuses_mid_merge",
        make_snapshot_cmd(&repo, "merge", &[], Some(&feature_wt))
    );
}

/// Leave `feature` holding an unmerged path with *no* operation open. A
/// conflicted `git stash pop` is the plainest way there: it leaves the index
/// conflicted and writes no state file, so the operation check cannot see it
/// and only the index knows.
fn stop_feature_on_conflicted_stash_pop(repo: &mut TestRepo) -> PathBuf {
    let feature_wt = repo.add_worktree("feature");
    repo.commit_in_worktree(&feature_wt, "conflict.txt", "base\n", "Base edit");

    let git = |repo: &TestRepo, args: &[&str]| {
        repo.git_command()
            .current_dir(&feature_wt)
            .args(args.iter().copied())
            .run()
            .unwrap();
    };
    fs::write(feature_wt.join("conflict.txt"), "stashed\n").unwrap();
    git(repo, &["stash"]);
    fs::write(feature_wt.join("conflict.txt"), "committed\n").unwrap();
    git(repo, &["commit", "-am", "Conflicting edit"]);
    // Pops onto a line the commit already changed, so the merge fails.
    git(repo, &["stash", "pop"]);

    assert!(
        !worktree_git_dir(repo, &feature_wt)
            .join("MERGE_HEAD")
            .exists(),
        "a conflicted stash pop should leave no operation state behind"
    );

    feature_wt
}

/// `wt step squash` rewrites history, so an operation already replaying commits
/// blocks it for the same reason it blocks `wt merge` — and mid-rebase the
/// detached HEAD would otherwise get blamed, pointing at `git switch`.
#[rstest]
fn test_step_squash_refuses_mid_merge(mut repo: TestRepo) {
    let feature_wt = stop_feature_mid_merge(&mut repo);
    let head_before = repo.head_sha_in(&feature_wt);

    assert_cmd_snapshot!(
        "step_squash_refuses_mid_merge",
        make_snapshot_cmd(&repo, "step", &["squash", "--yes"], Some(&feature_wt))
    );
    assert_eq!(
        repo.head_sha_in(&feature_wt),
        head_before,
        "the refusal must leave HEAD alone; squashing here would commit the conflict markers"
    );
}

/// The index is the authority on conflicts, not the state files: `wt step
/// commit` stages on the user's behalf, and `git add -A` would resolve an
/// unmerged path to whatever is on disk — conflict markers included — taking
/// git's own refusal to commit with it.
#[rstest]
fn test_step_commit_refuses_unmerged_paths(mut repo: TestRepo) {
    let feature_wt = stop_feature_on_conflicted_stash_pop(&mut repo);
    let head_before = repo.head_sha_in(&feature_wt);

    assert_cmd_snapshot!(
        "step_commit_refuses_unmerged_paths",
        make_snapshot_cmd(&repo, "step", &["commit", "--yes"], Some(&feature_wt))
    );
    assert_eq!(
        repo.head_sha_in(&feature_wt),
        head_before,
        "the refusal must leave HEAD alone; committing here would commit the conflict markers"
    );
}

/// `wt merge` stages through the commit and squash steps, so it needs the same
/// index gate — under its own name. Delegating the refusal to the step would
/// answer `wt merge` with "Cannot squash".
#[rstest]
fn test_merge_refuses_unmerged_paths(mut repo: TestRepo) {
    let feature_wt = stop_feature_on_conflicted_stash_pop(&mut repo);
    let head_before = repo.head_sha_in(&feature_wt);

    assert_cmd_snapshot!(
        "merge_refuses_unmerged_paths",
        make_snapshot_cmd(&repo, "merge", &["--yes"], Some(&feature_wt))
    );
    assert_eq!(
        repo.head_sha_in(&feature_wt),
        head_before,
        "the refusal must leave HEAD alone; merging here would commit the conflict markers"
    );
}

/// The early refusal runs *before* the pre-commit hooks, so that a doomed
/// commit runs no project commands — which leaves a window the early refusal
/// structurally cannot see: a hook is arbitrary project code, free to leave an
/// unmerged index behind after that check has passed. `git add -A` would then
/// collapse it and commit the markers. Only the check inside
/// `WorkingTree::stage`, with nothing between it and the `git add`, catches
/// this.
#[rstest]
fn test_step_commit_refuses_hook_created_conflict(mut repo: TestRepo) {
    // A pre-commit hook that conflicts the index. It unstages first because
    // Worktrunk stages before the hooks run and `git merge` refuses to start
    // with a dirty index. `|| true` so the hook succeeds and the commit
    // proceeds to staging; output suppressed to keep git's own wording out of
    // the snapshot.
    repo.write_project_config(
        r#"pre-commit = "git reset -q && git merge side >/dev/null 2>&1 || true""#,
    );
    repo.run_git(&["add", ".config/wt.toml"]);
    repo.run_git(&["commit", "-m", "Add project config"]);

    fs::write(repo.root_path().join("conflict.txt"), "base\n").unwrap();
    repo.run_git(&["add", "conflict.txt"]);
    repo.run_git(&["commit", "-m", "Base edit"]);
    repo.run_git(&["checkout", "-b", "side"]);
    fs::write(repo.root_path().join("conflict.txt"), "side\n").unwrap();
    repo.run_git(&["commit", "-am", "Conflicting edit on side"]);
    repo.run_git(&["checkout", "main"]);

    let feature_wt = repo.add_worktree("feature");
    repo.commit_in_worktree(&feature_wt, "conflict.txt", "theirs\n", "Conflicting edit");
    // Something for the commit to do, so it reaches the staging step.
    fs::write(feature_wt.join("other.txt"), "new\n").unwrap();

    let head_before = repo.head_sha_in(&feature_wt);
    let unmerged_before = repo
        .git_command()
        .args(["diff", "--name-only", "--diff-filter=U"])
        .current_dir(&feature_wt)
        .run()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&unmerged_before.stdout)
            .trim()
            .is_empty(),
        "the index must be clean when the early refusal runs — the hook is what conflicts it"
    );

    assert_cmd_snapshot!(
        "step_commit_refuses_hook_created_conflict",
        make_snapshot_cmd(&repo, "step", &["commit", "--yes"], Some(&feature_wt))
    );
    assert_eq!(
        repo.head_sha_in(&feature_wt),
        head_before,
        "the refusal must leave HEAD alone; committing here would commit the conflict markers"
    );
    let committed = repo
        .git_command()
        .args(["show", "HEAD:conflict.txt"])
        .current_dir(&feature_wt)
        .run()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&committed.stdout).contains("<<<<<<<"),
        "no commit may carry conflict markers"
    );
}

// =============================================================================
// JSON output tests
// =============================================================================

/// `step rebase --format=json` reports `up_to_date` when nothing to do.
#[rstest]
fn test_step_rebase_up_to_date_json(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");
    let output = repo
        .wt_command()
        .args(["step", "rebase", "--format=json"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(output.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    assert_eq!(parsed["outcome"], "up_to_date");
    assert_eq!(parsed["target"], "main");
}

/// An annotated-tag target is peeled before the up-to-date check.
///
/// `git merge-base` resolves an annotated tag to the commit it points at, so
/// comparing it against an unpeeled `rev-parse` never matches: the branch was
/// reported as needing a rebase, and `wt step rebase <tag>` replayed nothing
/// while printing "Rebased onto <tag>" and emitting `"outcome": "rebased"`.
/// The lightweight tag is the single-factor control — same graph, same commit,
/// and it always took the `up_to_date` path. `test_step_rebase_accepts_tag`
/// cannot stand in for this: its `git tag v1.0` is lightweight, so its ref
/// resolves straight to a commit and it passed under the old code too.
#[rstest]
fn test_step_rebase_annotated_tag_is_peeled(mut repo: TestRepo) {
    repo.run_git(&["tag", "-a", "v1.0.0", "-m", "release"]);
    repo.run_git(&["tag", "v1.0.0-lw"]);
    let feature_wt = repo.add_worktree_with_commit("feature", "f.txt", "x", "feat: x");

    for tag in ["v1.0.0", "v1.0.0-lw"] {
        let output = repo
            .wt_command()
            .args(["step", "rebase", tag, "--format=json"])
            .current_dir(&feature_wt)
            .output()
            .unwrap();
        assert!(output.status.success());
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
        assert_eq!(
            parsed["outcome"], "up_to_date",
            "{tag}: branch already sits on the tagged commit, so nothing should replay"
        );
        assert_eq!(parsed["target"], tag);
    }
}

/// `step rebase --format=json` reports `fast_forwarded` when target advanced cleanly.
#[rstest]
fn test_step_rebase_fast_forwarded_json(mut repo: TestRepo) {
    // feature created BEFORE main advances → main is ahead, feature has no new commits
    let feature_wt = repo.add_worktree("feature");
    fs::write(repo.root_path().join("main-update.txt"), "x").unwrap();
    repo.run_git(&["add", "main-update.txt"]);
    repo.run_git(&["commit", "-m", "Update main"]);

    let output = repo
        .wt_command()
        .args(["step", "rebase", "--format=json"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(output.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    assert_eq!(parsed["outcome"], "fast_forwarded");
    assert_eq!(parsed["target"], "main");
}

/// `step commit --format=json` reports the new commit's SHA + message + stage_mode.
#[rstest]
fn test_step_commit_json(repo: TestRepo) {
    fs::write(repo.root_path().join("file1.txt"), "content").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "commit", "--no-hooks", "--format=json"])
        .env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'feat: add file'",
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "step commit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    let sha = parsed["commit"].as_str().expect("commit SHA");
    assert_eq!(sha, repo.git_output(&["rev-parse", "HEAD"]));
    assert_eq!(sha.len(), 40, "expected full 40-char SHA, got {sha}");
    assert_eq!(parsed["message"], "feat: add file");
    // Without --stage on the CLI, the resolved default ("all") is emitted —
    // not null. Scripters get a stable identifier for what was applied.
    assert_eq!(parsed["stage_mode"], "all");
}

/// `step squash --format=json` reports `no_commits_ahead` cleanly.
#[rstest]
fn test_step_squash_no_commits_json(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");
    let output = repo
        .wt_command()
        .args(["step", "squash", "--format=json"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(output.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    assert_eq!(parsed["outcome"], "no_commits_ahead");
    assert_eq!(parsed["target"], "main");
}

/// `step squash --format=json` reports `already_single_commit` when nothing to squash.
#[rstest]
fn test_step_squash_already_single_commit_json(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree_with_commit("feature", "f.txt", "x", "feat: single");
    let output = repo
        .wt_command()
        .args(["step", "squash", "--format=json"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(output.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    assert_eq!(parsed["outcome"], "already_single_commit");
}

/// `step squash --format=json` reports `squashed` with the new commit's full
/// SHA and the LLM-generated message when there are multiple commits to squash.
#[rstest]
fn test_step_squash_squashed_json(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree_with_commit("feature", "a.txt", "1", "feat: a");
    fs::write(feature_wt.join("b.txt"), "2").unwrap();
    repo.git_command()
        .current_dir(&feature_wt)
        .args(["add", "b.txt"])
        .run()
        .unwrap();
    repo.git_command()
        .current_dir(&feature_wt)
        .args(["commit", "-m", "feat: b"])
        .run()
        .unwrap();

    let output = repo
        .wt_command()
        .args(["step", "squash", "--no-hooks", "--format=json"])
        .current_dir(&feature_wt)
        .env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'feat: combined ab'",
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "step squash failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    assert_eq!(parsed["outcome"], "squashed");
    let sha = parsed["commit"].as_str().expect("commit SHA");
    assert_eq!(sha.len(), 40);
    assert_eq!(parsed["message"], "feat: combined ab");
    assert_eq!(parsed["stage_mode"], "all");
}

/// `step squash --format=json` reports `no_net_changes` when commits cancel
/// each other out so the squash produces an empty diff.
#[rstest]
fn test_step_squash_no_net_changes_json(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");
    let file_path = feature_wt.join("file.txt");
    let initial = std::fs::read_to_string(&file_path).unwrap();

    repo.commit_in_worktree(&feature_wt, "file.txt", "change1", "change 1");
    repo.commit_in_worktree(&feature_wt, "file.txt", "change2", "change 2");
    repo.commit_in_worktree(&feature_wt, "file.txt", &initial, "revert to initial");

    let output = repo
        .wt_command()
        .args(["step", "squash", "--no-hooks", "--format=json"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "step squash failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    assert_eq!(parsed["outcome"], "no_net_changes");
    assert_eq!(
        repo.git_output(&["rev-parse", "feature"]),
        repo.git_output(&["rev-parse", "main"]),
        "commits that cancel out squash to nothing, leaving the branch at the merge base"
    );
}

/// The squash commit is made on a detached HEAD, so the branch keeps its
/// commits until that commit exists: git's own `pre-commit` hook still gates
/// the squash, and rejecting it leaves the branch, HEAD and the history
/// exactly as they were. Without the hook the same squash lands on the branch.
#[rstest]
fn test_step_squash_failed_commit_leaves_branch_intact(repo_with_multi_commit_feature: TestRepo) {
    let repo = &repo_with_multi_commit_feature;
    let feature_wt = &repo.worktrees["feature"];
    let feature_dir = feature_wt.to_str().unwrap();

    let hook = repo.root_path().join(".git/hooks/pre-commit");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\necho REJECTED-BY-GIT-HOOK >&2\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let squash = || {
        repo.wt_command()
            .args(["step", "squash", "--no-hooks"])
            .current_dir(feature_wt)
            .env(
                "WORKTRUNK_COMMIT__GENERATION__COMMAND",
                "cat >/dev/null && echo 'squash: combined'",
            )
            .output()
            .unwrap()
    };
    let original_tip = repo.git_output(&["rev-parse", "feature"]);

    let output = squash();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("REJECTED-BY-GIT-HOOK"),
        "git's pre-commit hook must gate the squash commit: {stderr}"
    );
    assert_eq!(
        repo.git_output(&["rev-parse", "feature"]),
        original_tip,
        "a rejected squash commit must leave the branch at its original tip"
    );
    assert_eq!(
        repo.git_output(&["-C", feature_dir, "symbolic-ref", "HEAD"]),
        "refs/heads/feature",
        "HEAD must be back on the branch"
    );

    fs::remove_file(&hook).unwrap();
    let output = squash();
    assert!(
        output.status.success(),
        "squash failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        repo.git_output(&["rev-parse", "feature^"]),
        repo.git_output(&["rev-parse", "main"]),
        "the squash commit sits directly on the merge base"
    );
    assert_eq!(
        repo.git_output(&["log", "-1", "--format=%s", "feature"]),
        "squash: combined"
    );
    assert_eq!(
        repo.git_output(&["-C", feature_dir, "symbolic-ref", "HEAD"]),
        "refs/heads/feature"
    );
    assert_eq!(
        repo.git_output(&["-C", feature_dir, "rev-parse", "ORIG_HEAD"]),
        original_tip
    );
}

/// A writer that moves the branch while the squash commit is being built loses
/// nothing: the compare-and-swap that moves the branch refuses rather than
/// clobbering the other write, and HEAD goes back on the branch.
#[rstest]
fn test_step_squash_refuses_when_the_branch_moves_mid_squash(
    repo_with_multi_commit_feature: TestRepo,
) {
    let repo = &repo_with_multi_commit_feature;
    let feature_wt = &repo.worktrees["feature"];
    let feature_dir = feature_wt.to_str().unwrap();

    // `pre-commit` runs inside the squash's `git commit`, which is exactly the
    // window a concurrent writer would move the branch in.
    let hook = repo.root_path().join(".git/hooks/pre-commit");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(
        &hook,
        "#!/bin/sh\ngit update-ref refs/heads/feature \"$(git rev-parse main)\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let output = repo
        .wt_command()
        .args(["step", "squash", "--no-hooks"])
        .current_dir(feature_wt)
        .env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'squash: combined'",
        )
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("Failed to update"),
        "a branch that moved mid-squash must refuse the update: {stderr}"
    );
    assert_eq!(
        repo.git_output(&["rev-parse", "feature"]),
        repo.git_output(&["rev-parse", "main"]),
        "the other writer's value stands"
    );
    assert_eq!(
        repo.git_output(&["-C", feature_dir, "symbolic-ref", "HEAD"]),
        "refs/heads/feature",
        "HEAD must be back on the branch"
    );
}

/// Git's own hooks can run for a long time inside the squash. Ctrl-C there, or a
/// SIGTERM to wt alone, ends the hook and leaves the worktree on its branch, with
/// the commits it had.
#[cfg(unix)]
#[rstest]
#[case::ctrl_c(nix::sys::signal::Signal::SIGINT)]
#[case::terminated(nix::sys::signal::Signal::SIGTERM)]
fn test_step_squash_interrupted_in_git_hook_keeps_the_branch(
    repo_with_multi_commit_feature: TestRepo,
    #[case] signal: nix::sys::signal::Signal,
) {
    let repo = &repo_with_multi_commit_feature;
    let feature_dir = repo.worktrees["feature"].to_str().unwrap();
    let ready = repo.root_path().join("hook-ready");
    use std::os::unix::fs::PermissionsExt;
    let hook = repo.root_path().join(".git/hooks/pre-commit");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\necho ready > '{}'\nexec sleep 30\n",
            ready.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(repo.worktrees["feature"].join("new.txt"), "uncommitted").unwrap();
    let original_tip = repo.git_output(&["rev-parse", "feature"]);

    let mut command = repo.wt_command();
    command
        .args(["step", "squash", "--no-hooks"])
        .current_dir(&repo.worktrees["feature"])
        .env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'squash: combined'",
        )
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut job =
        crate::common::SignalJob::spawn_command(repo, command, repo.root_path().join("release"));
    crate::common::wait_for_file_content(&ready);
    let sent = std::time::Instant::now();
    if signal == nix::sys::signal::Signal::SIGTERM {
        nix::sys::signal::kill(job.pid(), signal).unwrap();
    } else {
        nix::sys::signal::killpg(job.group(), signal).unwrap();
    }
    let status = job.wait();

    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(signal as i32), "{status:?}");
    assert!(sent.elapsed() < std::time::Duration::from_secs(20));
    let head = repo
        .git_command()
        .args(["-C", feature_dir, "symbolic-ref", "HEAD"])
        .run()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).trim(),
        "refs/heads/feature",
        "HEAD must be back on the branch"
    );
    assert_eq!(repo.git_output(&["rev-parse", "feature"]), original_tip);
    assert_eq!(
        repo.git_output(&["-C", feature_dir, "status", "--porcelain"]),
        "A  new.txt"
    );
}

/// A commit that someone else makes in the worktree while Git's `pre-commit` hook
/// runs lands on the detached HEAD. The squash fails and keeps it in a backup.
#[cfg(unix)]
#[rstest]
fn test_step_squash_keeps_a_commit_made_during_git_hook(repo_with_multi_commit_feature: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let repo = &repo_with_multi_commit_feature;
    let feature_dir = repo.worktrees["feature"].to_str().unwrap();
    let hook = repo.root_path().join(".git/hooks/pre-commit");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(
        &hook,
        "#!/bin/sh\nunset GIT_INDEX_FILE\ngit commit --no-verify --allow-empty -m 'Someone else'\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let original_tip = repo.git_output(&["rev-parse", "feature"]);

    let output = repo
        .wt_command()
        .args(["step", "squash", "--no-hooks"])
        .current_dir(&repo.worktrees["feature"])
        .env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'squash: combined'",
        )
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("Backup created"), "{stderr}");
    assert_eq!(
        repo.git_output(&["-C", feature_dir, "symbolic-ref", "HEAD"]),
        "refs/heads/feature"
    );
    assert_eq!(repo.git_output(&["rev-parse", "feature"]), original_tip);
    assert_eq!(
        repo.git_output(&["log", "-1", "--format=%s", "refs/wt-backup/feature"]),
        "Someone else"
    );
}

/// When HEAD can't be put back on the branch after a failed squash commit, the
/// error says how to do it by hand — the worktree is left detached otherwise.
#[cfg(unix)]
#[rstest]
fn test_step_squash_reports_how_to_reattach_head(repo_with_multi_commit_feature: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let repo = &repo_with_multi_commit_feature;
    let feature_wt = &repo.worktrees["feature"];
    let feature_dir = feature_wt.to_str().unwrap();

    // The hook leaves a stale HEAD.lock in the worktree's git directory before
    // rejecting the commit, so the reattach that follows can't write HEAD
    // either, whatever the user's privileges.
    let hook = repo.root_path().join(".git/hooks/pre-commit");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(
        &hook,
        "#!/bin/sh\ntouch \"$(git rev-parse --absolute-git-dir)/HEAD.lock\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let output = repo
        .wt_command()
        .args(["step", "squash", "--no-hooks"])
        .current_dir(feature_wt)
        .env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'squash: combined'",
        )
        .output()
        .unwrap();

    let git_dir =
        PathBuf::from(repo.git_output(&["-C", feature_dir, "rev-parse", "--absolute-git-dir"]));
    fs::remove_file(git_dir.join("HEAD.lock")).unwrap();
    repo.run_git(&[
        "-C",
        feature_dir,
        "symbolic-ref",
        "HEAD",
        "refs/heads/feature",
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("git symbolic-ref HEAD refs/heads/feature"),
        "a failed reattach must say how to put HEAD back: {stderr}"
    );
}

/// `step rebase --format=json` reports `rebased` (not `fast_forwarded`) when
/// the feature branch has its own commits that need to be replayed onto a
/// moved target.
#[rstest]
fn test_step_rebase_rebased_json(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree_with_commit("feature", "f.txt", "x", "feat: f");
    // Advance main with an unrelated commit so feature must be rebased.
    fs::write(repo.root_path().join("main-update.txt"), "y").unwrap();
    repo.run_git(&["add", "main-update.txt"]);
    repo.run_git(&["commit", "-m", "update main"]);

    let output = repo
        .wt_command()
        .args(["step", "rebase", "--format=json"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "step rebase failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    assert_eq!(parsed["outcome"], "rebased");
    assert_eq!(parsed["target"], "main");
}

/// `step commit --show-prompt --format=json` is rejected — show-prompt emits
/// raw text that would corrupt JSON output.
#[rstest]
fn test_step_commit_show_prompt_with_json_rejected(repo: TestRepo) {
    let output = repo
        .wt_command()
        .args(["step", "commit", "--show-prompt", "--format=json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot be combined with --format=json"),
        "stderr: {stderr}"
    );
}

/// Same guard for squash.
#[rstest]
fn test_step_squash_show_prompt_with_json_rejected(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");
    let output = repo
        .wt_command()
        .args(["step", "squash", "--show-prompt", "--format=json"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot be combined with --format=json"),
        "stderr: {stderr}"
    );
}

// =============================================================================
// Target validation tests
// =============================================================================

#[rstest]
fn test_merge_invalid_target(mut repo: TestRepo) {
    // Create a feature worktree
    let feature_wt = repo.add_worktree("feature");

    // Try to merge into nonexistent branch - should fail with clear error
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["nonexistent-branch"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_step_rebase_invalid_target(mut repo: TestRepo) {
    // Create a feature worktree
    let feature_wt = repo.add_worktree("feature");

    // Try to rebase onto nonexistent ref - should fail with clear error
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["rebase", "nonexistent-ref"],
        Some(&feature_wt)
    ));
}

#[rstest]
fn test_step_rebase_accepts_tag(mut repo: TestRepo) {
    // Create a tag on main
    repo.run_git(&["tag", "v1.0"]);

    // Advance main
    fs::write(repo.root_path().join("after-tag.txt"), "content").unwrap();
    repo.run_git(&["add", "after-tag.txt"]);
    repo.run_git(&["commit", "-m", "After tag"]);

    // Create feature from current main
    let feature_wt = repo.add_worktree("feature");

    // Rebase onto the tag - should work (commit-ish accepted)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "step",
        &["rebase", "v1.0"],
        Some(&feature_wt)
    ));
}

// =============================================================================
// Behavior verification: --squash with --no-commit
// =============================================================================

/// Verify that `--squash` is correctly ignored when `--no-commit` is passed.
///
/// This is expected behavior: squashing creates a single commit from multiple
/// commits. If `--no-commit` is passed, there's no commit to create, so squash
/// has no effect. The merge proceeds as a fast-forward to the target.
#[rstest]
fn test_merge_squash_ignored_with_no_commit(repo_with_multi_commit_feature: TestRepo) {
    let repo = &repo_with_multi_commit_feature;
    let feature_wt = &repo.worktrees["feature"];

    // With --no-commit, squash has no effect - the merge fast-forwards
    // to main without creating any new commits
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main", "--squash", "--no-commit", "--no-remove"],
        Some(feature_wt)
    ));
}

// =============================================================================
// --no-ff merge (creates merge commit via commit-tree)
// =============================================================================

/// Basic --no-ff merge: single commit on feature, creates a merge commit on target.
#[rstest]
fn test_merge_no_ff_basic(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;

    // Merge with --no-ff and --no-remove so we can inspect the result
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--no-ff", "--no-remove"],
        Some(&feature_wt)
    ));

    // Verify a merge commit was created (HEAD on main should have 2 parents)
    let parent_count = repo.git_output(&["cat-file", "-p", "main"]);
    let parents: Vec<&str> = parent_count
        .lines()
        .filter(|l| l.starts_with("parent "))
        .collect();
    assert_eq!(
        parents.len(),
        2,
        "Merge commit should have exactly 2 parents"
    );

    // Verify the merge commit message
    let commit_msg = repo.git_output(&["log", "-1", "--format=%s", "main"]);
    assert_eq!(commit_msg, "Merge branch 'feature' into main");
}

/// --no-ff merge with multiple commits (no squash): all commits preserved plus merge commit.
#[rstest]
fn test_merge_no_ff_multi_commit(repo_with_multi_commit_feature: TestRepo) {
    let repo = &repo_with_multi_commit_feature;
    let feature_wt = &repo.worktrees["feature"];

    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main", "--no-ff", "--no-squash", "--no-remove"],
        Some(feature_wt)
    ));

    // Verify merge commit has 2 parents
    let parent_count = repo.git_output(&["cat-file", "-p", "main"]);
    let parents: Vec<&str> = parent_count
        .lines()
        .filter(|l| l.starts_with("parent "))
        .collect();
    assert_eq!(
        parents.len(),
        2,
        "Merge commit should have exactly 2 parents"
    );

    // Verify individual commits are preserved (3 commits on main: initial + merge,
    // with 2 feature commits reachable via second parent)
    let log = repo.git_output(&["log", "--oneline", "--graph", "main"]);
    assert!(log.contains("Merge branch"), "Should contain merge commit");
}

/// --no-ff merge with squash: squash first, then merge commit wrapping single squashed commit.
#[rstest]
fn test_merge_no_ff_with_squash(repo_with_multi_commit_feature: TestRepo) {
    let repo = &repo_with_multi_commit_feature;
    let feature_wt = &repo.worktrees["feature"];

    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main", "--no-ff", "--no-remove"],
        Some(feature_wt)
    ));

    // Verify merge commit has 2 parents
    let parent_count = repo.git_output(&["cat-file", "-p", "main"]);
    let parents: Vec<&str> = parent_count
        .lines()
        .filter(|l| l.starts_with("parent "))
        .collect();
    assert_eq!(
        parents.len(),
        2,
        "Merge commit should have exactly 2 parents"
    );
}

/// --no-ff via user config (no CLI flag needed).
#[rstest]
fn test_merge_no_ff_from_config(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;

    // Write user config with ff = false
    fs::write(repo.test_config_path(), "[merge]\nff = false\n").unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--no-remove"],
        Some(&feature_wt)
    ));

    // Verify merge commit was created
    let parent_count = repo.git_output(&["cat-file", "-p", "main"]);
    let parents: Vec<&str> = parent_count
        .lines()
        .filter(|l| l.starts_with("parent "))
        .collect();
    assert_eq!(
        parents.len(),
        2,
        "Config-driven --no-ff should create merge commit"
    );
}

/// --ff CLI flag overrides config ff = false.
#[rstest]
fn test_merge_ff_flag_overrides_config(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;

    // Write user config with ff = false
    fs::write(repo.test_config_path(), "[merge]\nff = false\n").unwrap();

    // --ff should override config and do a fast-forward
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--ff", "--no-remove"],
        Some(&feature_wt)
    ));

    // Verify NO merge commit (fast-forward: HEAD on main should have 1 parent)
    let parent_count = repo.git_output(&["cat-file", "-p", "main"]);
    let parents: Vec<&str> = parent_count
        .lines()
        .filter(|l| l.starts_with("parent "))
        .collect();
    assert_eq!(
        parents.len(),
        1,
        "--ff should override config and fast-forward"
    );
}

/// --no-ff with diverged branches: rebase first, then merge commit.
#[rstest]
fn test_merge_no_ff_with_rebase(mut repo: TestRepo) {
    let repo = &mut repo;
    let main_wt = repo.root_path().to_path_buf();
    let feature_wt = repo.add_worktree("feature");

    // Make a commit on feature
    repo.commit_in_worktree(&feature_wt, "feature.txt", "feature content", "Add feature");

    // Make a commit on main (diverge)
    repo.commit_in_worktree(&main_wt, "main.txt", "main content", "Advance main");

    // Merge with --no-ff: should rebase first, then create merge commit
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main", "--no-ff", "--no-squash", "--no-remove"],
        Some(&feature_wt)
    ));

    // Verify merge commit has 2 parents
    let parent_count = repo.git_output(&["cat-file", "-p", "main"]);
    let parents: Vec<&str> = parent_count
        .lines()
        .filter(|l| l.starts_with("parent "))
        .collect();
    assert_eq!(parents.len(), 2, "Should create merge commit after rebase");
}

/// --no-ff when already up to date (no commits to merge).
#[rstest]
fn test_merge_no_ff_already_up_to_date(mut repo: TestRepo) {
    let repo = &mut repo;
    let feature_wt = repo.add_worktree("feature");

    // Don't make any commits on feature - it's at the same point as main
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main", "--no-ff", "--no-remove"],
        Some(&feature_wt)
    ));
}

/// --no-ff with diverged branches and --no-rebase: fails because rebase is required.
///
/// When branches have diverged and --no-rebase is set, the merge cannot proceed
/// because --no-ff still requires a fast-forward relationship (rebase first, then
/// merge commit). This verifies the error path.
#[rstest]
fn test_merge_no_ff_diverged_no_rebase(mut repo: TestRepo) {
    let repo = &mut repo;
    let main_wt = repo.root_path().to_path_buf();
    let feature_wt = repo.add_worktree("feature");

    // Make a commit on feature
    repo.commit_in_worktree(&feature_wt, "feature.txt", "feature content", "Add feature");

    // Make a commit on main (diverge)
    repo.commit_in_worktree(&main_wt, "main.txt", "main content", "Advance main");

    // With --no-rebase, the merge fails because branches have diverged
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main", "--no-ff", "--no-rebase", "--no-remove"],
        Some(&feature_wt)
    ));
}

/// --no-ff merge succeeds and syncs target worktree via read-tree.
///
/// Verifies that after a --no-ff merge, the target worktree's working tree
/// reflects the merge commit (not the old HEAD).
#[rstest]
fn test_merge_no_ff_syncs_target_worktree(mut repo: TestRepo) {
    let repo = &mut repo;
    let main_wt = repo.root_path().to_path_buf();
    let feature_wt = repo.add_worktree("feature");

    // Make a commit on feature that adds a new file
    repo.commit_in_worktree(
        &feature_wt,
        "feature.txt",
        "feature content",
        "Add feature file",
    );

    // Merge with --no-ff
    let output = repo
        .wt_command()
        .args(["merge", "main", "--no-ff", "--no-remove"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "merge should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify the feature file exists in the main worktree (read-tree synced it)
    assert!(
        main_wt.join("feature.txt").exists(),
        "Target worktree should contain the merged file after read-tree"
    );

    // Verify the merge commit is on main
    let commit_msg = repo.git_output(&["log", "-1", "--format=%s", "main"]);
    assert_eq!(commit_msg, "Merge branch 'feature' into main");

    // Verify the target worktree HEAD matches the main branch tip
    let main_tip = repo.git_output(&["rev-parse", "main"]);
    let wt_head_output = repo
        .git_command()
        .args(["rev-parse", "HEAD"])
        .current_dir(&main_wt)
        .run()
        .unwrap();
    let wt_head = String::from_utf8_lossy(&wt_head_output.stdout)
        .trim()
        .to_string();
    assert_eq!(
        main_tip, wt_head,
        "Target worktree HEAD should match main after read-tree"
    );
}

/// --no-ff merge with non-overlapping dirty files in the target worktree.
///
/// The target worktree has uncommitted changes at paths the merge doesn't
/// touch. The two-tree merge carries them in place — staged state preserved,
/// stash list untouched — while the merge commit lands.
#[rstest]
fn test_merge_no_ff_dirty_target_stays_in_place(mut repo: TestRepo) {
    let repo = &mut repo;
    let main_wt = repo.root_path().to_path_buf();

    // Non-overlapping uncommitted state in the target worktree: an untracked
    // file and a staged new file.
    fs::write(main_wt.join("notes.txt"), "temporary notes").unwrap();
    fs::write(main_wt.join("staged.txt"), "staged").unwrap();
    repo.run_git(&["add", "staged.txt"]);

    let feature_wt = repo.add_worktree("feature");
    repo.commit_in_worktree(&feature_wt, "feature.txt", "feature content", "Add feature");

    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main", "--no-ff", "--no-remove"],
        Some(&feature_wt)
    ));

    // The uncommitted changes never moved — staged state included.
    assert_eq!(
        fs::read_to_string(main_wt.join("notes.txt")).unwrap(),
        "temporary notes"
    );
    assert_eq!(
        repo.git_output(&["diff", "--cached", "--name-only"]),
        "staged.txt",
        "the staged entry must stay staged"
    );
    assert_eq!(
        repo.git_output(&["ls-files", "--others", "--exclude-standard"]),
        "notes.txt",
        "the untracked file must stay untracked"
    );

    // Nothing touches the stash list.
    let stash_list = repo.git_command().args(["stash", "list"]).run().unwrap();
    assert!(
        String::from_utf8_lossy(&stash_list.stdout)
            .trim()
            .is_empty(),
        "the merge must not create stash entries"
    );

    // Verify merge commit was created
    let parent_count = repo.git_output(&["cat-file", "-p", "main"]);
    let parents: Vec<&str> = parent_count
        .lines()
        .filter(|l| l.starts_with("parent "))
        .collect();
    assert_eq!(parents.len(), 2, "Should create merge commit");
}

/// --no-ff merge with overlapping dirty files in the target worktree.
///
/// The target worktree has uncommitted changes to a file that overlaps with
/// the merge range. The merge should fail safely without creating a merge
/// commit or losing the dirty changes.
#[rstest]
fn test_merge_no_ff_dirty_target_conflict(mut repo: TestRepo) {
    let repo = &mut repo;
    let main_wt = repo.root_path().to_path_buf();

    // Make main worktree dirty with a file that will conflict
    fs::write(main_wt.join("conflict.txt"), "old content").unwrap();

    let feature_wt =
        repo.add_worktree_with_commit("feature", "conflict.txt", "new content", "Add conflict");

    // Should fail due to conflicting uncommitted changes in target
    assert_cmd_snapshot!(make_snapshot_cmd(
        repo,
        "merge",
        &["main", "--no-ff", "--no-remove"],
        Some(&feature_wt)
    ));

    // Verify target worktree file is untouched
    let contents = fs::read_to_string(main_wt.join("conflict.txt")).unwrap();
    assert_eq!(
        contents, "old content",
        "Target dirty file should be untouched"
    );

    // Verify no stash was created
    let stash_list = repo.git_command().args(["stash", "list"]).run().unwrap();
    assert!(
        String::from_utf8_lossy(&stash_list.stdout)
            .trim()
            .is_empty(),
        "No stash should be created on conflict"
    );

    // Verify no merge commit was created (main should not have 2 parents)
    let parent_count = repo.git_output(&["cat-file", "-p", "main"]);
    let parents: Vec<&str> = parent_count
        .lines()
        .filter(|l| l.starts_with("parent "))
        .collect();
    assert!(
        parents.len() < 2,
        "No merge commit should be created on conflict"
    );
}

/// --no-ff merge fails whole when the target worktree can't be synced.
///
/// A locked index in the target worktree stands in for a sync failure in the
/// window after the upfront conflict check. The ref update is rolled back, so
/// the branch and its worktree move together or not at all — no half-landed
/// merge leaving the worktree stale behind its own branch.
#[rstest]
fn test_merge_no_ff_sync_failure_rolls_back(mut repo: TestRepo) {
    let repo = &mut repo;
    let main_wt = repo.root_path().to_path_buf();
    let feature_wt = repo.add_worktree("feature");

    repo.commit_in_worktree(&feature_wt, "feature.txt", "feature content", "Add feature");

    // Lock the target worktree's index to make the sync fail
    let target_before = repo.git_output(&["rev-parse", "main"]);
    let index_lock = main_wt.join(".git/index.lock");
    fs::write(&index_lock, "").unwrap();

    let output = repo
        .wt_command()
        .args(["merge", "main", "--no-ff", "--no-remove"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "a merge whose worktree sync fails must fail whole: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("rolled back"),
        "the error must say the ref change was rolled back: {stderr}"
    );

    // The rollback left the target exactly where it started — no merge commit.
    assert_eq!(
        repo.git_output(&["rev-parse", "main"]),
        target_before,
        "the ref update must be rolled back"
    );

    // Clean up lock so test teardown doesn't fail
    let _ = fs::remove_file(&index_lock);
}

/// --no-ff merge when the target branch has no checked-out worktree.
///
/// The merge should succeed without attempting read-tree (no worktree to sync).
#[rstest]
fn test_merge_no_ff_target_without_worktree(repo: TestRepo) {
    // Move primary off main so main has no worktree
    repo.switch_primary_to("develop");

    // Make a commit on develop so there's something to merge
    repo.commit_in_worktree(
        repo.root_path(),
        "feature.txt",
        "feature content",
        "Add feature",
    );

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--no-ff"],
        None
    ));

    // Verify merge commit was created
    let parent_count = repo.git_output(&["cat-file", "-p", "main"]);
    let parents: Vec<&str> = parent_count
        .lines()
        .filter(|l| l.starts_with("parent "))
        .collect();
    assert_eq!(
        parents.len(),
        2,
        "Should create merge commit even without target worktree"
    );
}

// ============================================================================
// Post-merge pipeline test (Bug 1 regression test)
// ============================================================================

#[rstest]
fn test_merge_post_merge_pipeline_serial_ordering(mut repo: TestRepo) {
    // Post-merge with a pipeline config (list form) should preserve serial ordering.
    // Before the fix, pipelines were flattened into independent background commands,
    // losing serial/concurrent semantics.
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        r#"post-merge = [
    "echo STEP_ONE_DONE > step_one_marker.txt",
    "cat step_one_marker.txt > step_two_saw_one.txt"
]
"#,
    )
    .unwrap();

    repo.commit("Add pipeline config");

    let feature_wt = repo.add_feature();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "merge",
        &["main", "--yes"],
        Some(&feature_wt)
    ));

    // Step 2 reads step 1's output. With pipeline semantics, step 2 runs after step 1.
    // Without pipeline semantics (flat), they'd race and step 2 would likely fail.
    let marker_file = repo.root_path().join("step_two_saw_one.txt");
    wait_for_file_content(&marker_file);

    let content = fs::read_to_string(&marker_file).unwrap();
    assert!(
        content.contains("STEP_ONE_DONE"),
        "Step 2 should see step 1's output (serial pipeline), got: {content}"
    );
}

// ============================================================================
// --format=json
// ============================================================================

#[rstest]
fn test_merge_json(repo: TestRepo) {
    let (repo, feature_wt) = merge_scenario(repo);

    let output = repo
        .wt_command()
        .args(["merge", "--format=json", "--yes", "--no-hooks"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_snapshot!(String::from_utf8_lossy(&output.stdout), @r#"
    {
      "branch": "feature",
      "target": "main",
      "committed": false,
      "squashed": false,
      "rebased": false,
      "merged": true,
      "removed": true
    }
    "#);
}

/// Uncommitted changes on a branch with no commits are committed, with nothing
/// to squash. The JSON says so, as the progress line does, whether or not
/// squashing is enabled.
#[rstest]
#[case::squash(&[])]
#[case::no_squash(&["--no-squash"])]
fn test_merge_json_reports_commit_without_squash(mut repo: TestRepo, #[case] args: &[&str]) {
    let feature_wt = repo.add_worktree("feature");
    fs::write(feature_wt.join("new.txt"), "new").unwrap();

    let output = repo
        .wt_command()
        .args(["merge", "--format=json", "--no-hooks"])
        .args(args)
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("Committed changes"), "{stderr}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["committed"], true, "{json}");
    assert_eq!(json["squashed"], false, "{json}");
}

/// Regression: post-merge integration check uses the LOCAL target ref, not the
/// upstream. When local `main` and `origin/main` have diverged, the merge just
/// performed lands in local `main` only — checking against `origin/main` would
/// falsely report the branch as unmerged and skip removal.
#[rstest]
fn test_merge_removes_branch_when_local_main_diverged_from_upstream(
    #[from(repo_with_remote)] mut repo: TestRepo,
) {
    let remote_path = repo.remote_path().unwrap().to_path_buf();

    // Advance origin/main with a remote-only commit (clone bare remote, commit, push).
    let github_sim = repo.home_path().join("github-sim");
    repo.run_git_in(
        repo.home_path(),
        &["clone", remote_path.to_str().unwrap(), "github-sim"],
    );
    fs::write(github_sim.join("remote-only.txt"), "remote only").unwrap();
    repo.run_git_in(&github_sim, &["add", "remote-only.txt"]);
    repo.run_git_in(&github_sim, &["commit", "-m", "Remote-only main commit"]);
    repo.run_git_in(&github_sim, &["push", "origin", "main"]);

    // Fetch origin so the local repo knows about origin/main, then add a
    // local-only commit so local main and origin/main diverge.
    repo.run_git(&["fetch", "origin"]);
    fs::write(repo.root_path().join("local-only.txt"), "local only").unwrap();
    repo.run_git(&["add", "local-only.txt"]);
    repo.run_git(&["commit", "-m", "Local-only main commit"]);

    // Sanity: local main and origin/main have diverged (neither is ancestor).
    assert!(
        !repo
            .git_command()
            .args(["merge-base", "--is-ancestor", "main", "origin/main"])
            .run()
            .unwrap()
            .status
            .success(),
        "local main should not be an ancestor of origin/main"
    );
    assert!(
        !repo
            .git_command()
            .args(["merge-base", "--is-ancestor", "origin/main", "main"])
            .run()
            .unwrap()
            .status
            .success(),
        "origin/main should not be an ancestor of local main"
    );

    // Create feature off current local main and add a commit.
    let feature_wt = repo.add_feature();

    // Merge — should detect integration against local main, not origin/main.
    let output = repo
        .wt_command()
        .args(["merge", "main", "--yes"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "merge should succeed despite local/upstream divergence\nstderr:\n{stderr}",
    );
    assert!(
        !stderr.contains("Branch unmerged"),
        "post-merge integration check must use local target, not upstream\nstderr:\n{stderr}",
    );

    // Branch should be deleted as part of the safe removal path.
    let branch_check = repo
        .git_command()
        .args(["rev-parse", "--verify", "--quiet", "refs/heads/feature"])
        .run()
        .unwrap();
    assert!(
        !branch_check.status.success(),
        "feature branch should be deleted after a clean merge"
    );
}

/// Set up the #3519 stale-local-default topology: origin/main advanced by two
/// commits (stand-ins for already-merged PRs) that the primary has fetched but
/// not fast-forwarded into its local main.
fn setup_stale_local_main(repo: &TestRepo) {
    let remote_path = repo.remote_path().unwrap().to_path_buf();
    let github_sim = repo.home_path().join("github-sim");
    repo.run_git_in(
        repo.home_path(),
        &["clone", remote_path.to_str().unwrap(), "github-sim"],
    );
    for (file, msg) in [
        ("upstream-1.txt", "Upstream PR 1 (already merged)"),
        ("upstream-2.txt", "Upstream PR 2 (already merged)"),
    ] {
        fs::write(github_sim.join(file), "upstream").unwrap();
        repo.run_git_in(&github_sim, &["add", file]);
        repo.run_git_in(&github_sim, &["commit", "-m", msg]);
    }
    repo.run_git_in(&github_sim, &["push", "origin", "main"]);

    // Fetch so origin/main is known locally, but leave local main stale —
    // behind origin/main by the two upstream commits.
    repo.run_git(&["fetch", "origin"]);
    assert!(
        !repo
            .git_command()
            .args(["merge-base", "--is-ancestor", "origin/main", "main"])
            .run()
            .unwrap()
            .status
            .success(),
        "setup: local main should be behind origin/main"
    );
}

/// Add a `feature` worktree branched from `base`, with commits for the given
/// (file, message) pairs.
fn add_feature_worktree(
    repo: &TestRepo,
    base: &str,
    commits: &[(&str, &str)],
) -> std::path::PathBuf {
    let feature_wt = repo.root_path().parent().unwrap().join("repo.feature");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "feature",
        feature_wt.to_str().unwrap(),
        base,
    ]);
    for (file, msg) in commits {
        fs::write(feature_wt.join(file), "feature").unwrap();
        repo.run_git_in(&feature_wt, &["add", file]);
        repo.run_git_in(&feature_wt, &["commit", "-m", msg]);
    }
    feature_wt
}

/// #3519: `wt merge` from a branch based on origin/main, with the primary's
/// local main left behind it, measures the squash against the *upstream* — so
/// only the branch's own commits fold — and the final fast-forward carries
/// local main through the upstream commits by their real SHAs.
///
/// Contrast with `test_merge_removes_branch_when_local_main_diverged_from_upstream`:
/// there the feature forks from the *shared base*, so the span is only the
/// feature's own commit and the merge proceeds against the local ref unchanged.
#[rstest]
fn test_merge_carries_stale_local_main_through_upstream(#[from(repo_with_remote)] repo: TestRepo) {
    setup_stale_local_main(&repo);
    let upstream_tip = repo.git_output(&["rev-parse", "origin/main"]);
    // Two feature commits so the squash step actually rewrites (one commit
    // takes the AlreadySingleCommit early-out).
    let feature_wt = add_feature_worktree(
        &repo,
        "origin/main",
        &[
            ("feature-1.txt", "feature commit one"),
            ("feature-2.txt", "feature commit two"),
        ],
    );

    let output = repo
        .wt_command()
        .args(["merge", "main", "--yes", "--no-hooks", "--no-remove"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "merge must carry a stale local main through its upstream\nstderr:\n{stderr}",
    );
    assert!(
        stderr.contains("2 commits behind"),
        "merge should announce the carry\nstderr:\n{stderr}",
    );

    // The squash folded only the branch's own commits: the merged tip sits
    // directly on the origin/main tip and its message names no upstream PR.
    assert_eq!(
        repo.git_output(&["rev-parse", "main^"]),
        upstream_tip,
        "squash commit must sit on the origin/main tip",
    );
    let tip_message = repo.git_output(&["log", "-1", "--format=%B", "main"]);
    assert!(
        tip_message.contains("feature commit one") && !tip_message.contains("Upstream PR"),
        "squash must fold only the branch's own commits\nmessage:\n{tip_message}",
    );
    // The upstream commits arrived by their real SHAs — main descends from
    // origin/main instead of duplicating its content.
    assert!(
        repo.git_command()
            .args(["merge-base", "--is-ancestor", "origin/main", "main"])
            .run()
            .unwrap()
            .status
            .success(),
        "origin/main must be an ancestor of the merged main",
    );
}

/// #3519 (standalone step): `wt step squash` measures against the target's
/// upstream when the local target ref is stale, folding only the branch's own
/// commits — and never touches the target ref at all.
#[rstest]
fn test_step_squash_measures_against_upstream_when_local_main_stale(
    #[from(repo_with_remote)] repo: TestRepo,
) {
    setup_stale_local_main(&repo);
    let stale_main = repo.git_output(&["rev-parse", "main"]);
    let upstream_tip = repo.git_output(&["rev-parse", "origin/main"]);
    let feature_wt = add_feature_worktree(
        &repo,
        "origin/main",
        &[
            ("feature-1.txt", "feature commit one"),
            ("feature-2.txt", "feature commit two"),
        ],
    );

    let output = repo
        .wt_command()
        .args(["step", "squash", "main", "--yes", "--no-hooks"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "step squash must succeed against the upstream span\nstderr:\n{stderr}",
    );

    // Only the branch's own commits folded: the squash sits on the origin/main
    // tip, and no upstream commit was swept into it.
    assert_eq!(
        repo.git_output(&["rev-parse", "feature^"]),
        upstream_tip,
        "squash commit must sit on the origin/main tip",
    );
    let tip_message = repo.git_output(&["log", "-1", "--format=%B", "feature"]);
    assert!(
        tip_message.contains("feature commit two") && !tip_message.contains("Upstream PR"),
        "squash must fold only the branch's own commits\nmessage:\n{tip_message}",
    );
    // A standalone squash rewrites the branch only — the target ref is not its
    // business.
    assert_eq!(
        repo.git_output(&["rev-parse", "main"]),
        stale_main,
        "step squash must never move the target ref",
    );
}

/// #3519 (standalone step): `wt step diff` shows what `wt merge` would squash,
/// so with a stale local main it diffs from the upstream fork point — the
/// branch's own files, not the upstream commits it was built on.
#[rstest]
fn test_step_diff_measures_against_upstream_when_local_main_stale(
    #[from(repo_with_remote)] repo: TestRepo,
) {
    setup_stale_local_main(&repo);
    let feature_wt =
        add_feature_worktree(&repo, "origin/main", &[("feature.txt", "feature commit")]);
    fs::write(feature_wt.join("untracked.txt"), "untracked").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "diff", "--", "--name-only"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "step diff failed\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert_snapshot!(String::from_utf8_lossy(&output.stdout), @"
    feature.txt
    untracked.txt
    ");
}

/// #3519 (standalone step): `wt step rebase` with a stale local target rebases
/// onto the target's *upstream*, replaying only the branch's own commits.
/// Rebasing onto the stale local ref would replay the upstream commits too,
/// duplicating them under new SHAs.
#[rstest]
fn test_step_rebase_targets_upstream_when_local_main_stale(
    #[from(repo_with_remote)] repo: TestRepo,
) {
    setup_stale_local_main(&repo);
    let stale_main = repo.git_output(&["rev-parse", "main"]);
    // A branch forked from the *old* local main tip that then merged
    // origin/main — non-linear history whose local-main span contains the
    // upstream commits, so the rebase step actually rewrites.
    let feature_wt = add_feature_worktree(
        &repo,
        "main",
        &[("feature.txt", "the one real feature commit")],
    );
    repo.run_git_in(&feature_wt, &["merge", "--no-edit", "origin/main"]);

    let output = repo
        .wt_command()
        .args(["step", "rebase", "main"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "step rebase must succeed onto the upstream\nstderr:\n{stderr}",
    );
    assert!(
        stderr.contains("origin/main"),
        "rebase should name the upstream it targeted\nstderr:\n{stderr}",
    );

    // The upstream commits stay by their real SHAs (origin/main is an
    // ancestor), the merge commit is linearized away, and the local target ref
    // is untouched.
    assert!(
        repo.git_command()
            .args(["merge-base", "--is-ancestor", "origin/main", "feature"])
            .run()
            .unwrap()
            .status
            .success(),
        "origin/main must be an ancestor of the rebased branch",
    );
    assert_eq!(
        repo.git_output(&["rev-list", "--merges", "--count", "feature"]),
        "0",
        "rebase must linearize the branch",
    );
    assert_eq!(
        repo.git_output(&["rev-parse", "main"]),
        stale_main,
        "step rebase must never move the target ref",
    );
}

/// Create branch `v1` with a commit of its own, a tag `v1` on `main`, and a
/// `feature` worktree with two commits on `main`.
fn setup_branch_and_tag_named_v1(repo: &TestRepo) -> PathBuf {
    let v1 = repo.root_path().parent().unwrap().join("repo.v1");
    repo.run_git(&["worktree", "add", "-b", "v1", v1.to_str().unwrap()]);
    repo.commit_in_worktree(&v1, "release.txt", "release", "release: only on v1");
    repo.run_git(&["tag", "v1", "main"]);
    add_feature_worktree(repo, "main", &[("a.txt", "one"), ("b.txt", "two")])
}

/// A target names the branch, though git reads a tag of the same name first.
#[rstest]
fn test_merge_into_branch_sharing_a_tags_name(repo: TestRepo) {
    let feature_wt = setup_branch_and_tag_named_v1(&repo);

    let output = repo
        .wt_command()
        .args(["merge", "v1", "--yes", "--no-hooks", "--no-remove"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        repo.git_output(&["rev-parse", "refs/heads/v1"]),
        repo.git_output(&["rev-parse", "feature"])
    );
    assert_eq!(
        repo.git_output(&["rev-list", "--count", "refs/tags/v1..refs/heads/v1"]),
        "2"
    );
}

/// `wt step diff` measures from the same branch `wt step rebase` replays onto.
#[rstest]
fn test_steps_read_a_target_sharing_a_tags_name_as_the_branch(repo: TestRepo) {
    let feature_wt = setup_branch_and_tag_named_v1(&repo);
    let step = |args: &[&str]| {
        let output = repo
            .wt_command()
            .arg("step")
            .args(args)
            .current_dir(&feature_wt)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    step(&["rebase", "v1"]);
    assert_eq!(
        repo.git_output(&["merge-base", "refs/heads/v1", "feature"]),
        repo.git_output(&["rev-parse", "refs/heads/v1"])
    );
    let diff = step(&["diff", "v1"]);
    assert!(
        diff.contains("a.txt") && !diff.contains("release.txt"),
        "{diff}"
    );
}

/// `wt merge` and `wt step push` move the target, so one only on a remote is
/// refused before the branch is rewritten.
#[rstest]
#[case::merge(&["merge", "shared", "--yes", "--no-hooks"])]
#[case::push(&["step", "push", "shared"])]
fn test_target_to_move_must_be_local(
    #[from(repo_with_remote)] repo: TestRepo,
    #[case] args: &[&str],
) {
    let theirs = repo.git_output(&["commit-tree", "-p", "main", "-m", "theirs", "main^{tree}"]);
    repo.run_git(&["update-ref", "refs/remotes/fork/shared", &theirs]);
    repo.run_git(&["remote", "add", "fork", "unused"]);
    repo.run_git(&["push", "origin", "main:shared"]);
    let feature_wt = add_feature_worktree(&repo, "main", &[("a.txt", "one"), ("b.txt", "two")]);
    let before = repo.git_output(&["rev-parse", "feature"]);

    let output = repo
        .wt_command()
        .args(args)
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(!output.status.success());
    for expected in ["exists only on remotes (", "wt switch fork/shared"] {
        assert!(stderr.contains(expected), "{stderr}");
    }
    assert_eq!(repo.git_output(&["rev-parse", "feature"]), before);
}

/// A target only on a remote means that remote's branch, as `--base` does.
#[rstest]
fn test_step_rebase_onto_branch_only_on_remote(#[from(repo_with_remote)] repo: TestRepo) {
    let theirs = repo.git_output(&["commit-tree", "-p", "main", "-m", "theirs", "main^{tree}"]);
    repo.run_git(&["push", "origin", &format!("{theirs}:refs/heads/shared")]);
    repo.run_git(&["fetch", "origin"]);
    let feature_wt = add_feature_worktree(&repo, "main", &[("a.txt", "one")]);

    let output = repo
        .wt_command()
        .args(["step", "rebase", "shared"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(repo.git_output(&["rev-parse", "feature~1"]), theirs);
}

/// #3519: a local target that has *diverged* from its upstream — its own
/// commits and behind — can never fast-forward to a branch based on the
/// upstream. The merge refuses up front, mutating nothing.
#[rstest]
fn test_merge_refuses_diverged_target_when_branch_based_on_upstream(
    #[from(repo_with_remote)] repo: TestRepo,
) {
    setup_stale_local_main(&repo);
    // Give local main its own commit so it diverges from origin/main.
    fs::write(repo.root_path().join("local-only.txt"), "local").unwrap();
    repo.run_git(&["add", "local-only.txt"]);
    repo.run_git(&["commit", "-m", "local-only commit on main"]);
    let diverged_main = repo.git_output(&["rev-parse", "main"]);
    let feature_wt = add_feature_worktree(
        &repo,
        "origin/main",
        &[("feature.txt", "the one real feature commit")],
    );

    let output = repo
        .wt_command()
        .args(["merge", "main", "--yes", "--no-hooks"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "merge must refuse a diverged local target\nstderr:\n{stderr}",
    );
    assert!(
        stderr.contains("has diverged"),
        "error should explain the divergence\nstderr:\n{stderr}",
    );
    assert_eq!(
        repo.git_output(&["rev-parse", "main"]),
        diverged_main,
        "local main must not be mutated by a refused merge",
    );
    assert!(
        repo.git_command()
            .args(["rev-parse", "--verify", "--quiet", "refs/heads/feature"])
            .run()
            .unwrap()
            .status
            .success(),
        "feature branch must survive a refused merge",
    );
}

/// Approval-boundary TOCTOU regression: a `post-merge` command that enters the
/// invoking worktree's `.config/wt.toml` only via the rebase — after the gate
/// froze the plan — must not run.
///
/// `wt merge` selects hooks from the feature worktree it runs in, at the gate,
/// then rebases that worktree onto the target. Here the target branch carries
/// an un-approved `post-merge`; the feature branch branched before it, so the
/// gate sees a clean config and freezes an empty *project* selection. The
/// rebase then brings the target's `.config/wt.toml` into the feature worktree,
/// but the executor runs only the frozen `ApprovedHookPlan` — a re-read of the
/// now-mutated config would be remote code execution on a fresh clone.
///
/// The wait is bounded *causally*, not by a fixed sleep: a user-config
/// `post-merge` (no approval, runs via the same background pipeline as project
/// post-merge, spawned by the same `announcer.flush()` before `wt merge`
/// returns) writes `control`. Observing `control` proves the post-merge
/// background runner has started and drained for this scenario on this
/// machine/load — the dominant CI-load failure mode (cold spawn under
/// llvm-cov) is then excluded, so the injected marker's absence is meaningful
/// rather than a fixed-timeout false negative. Sibling detached pipelines
/// (user vs project source) differ only by a `touch`'s sub-millisecond skew
/// once spawned; the short grace covers it.
#[rstest]
fn test_post_merge_hook_from_rebased_in_config_does_not_run(merge_scenario: (TestRepo, PathBuf)) {
    let (repo, feature_wt) = merge_scenario;

    // Markers live at the repo root — they outlive the feature worktree, which
    // `wt merge` removes.
    let control = repo.root_path().join("post-merge-control-ran");
    let injected = repo.root_path().join("injected-post-merge-ran");

    // Positive control: a user-config `post-merge` (needs no approval, always
    // selected). Its marker landing is the causal bound for the assertion.
    repo.write_test_config(&format!(
        "[post-merge]\ncontrol = \"touch {}\"\n",
        control.to_slash_lossy()
    ));

    // The target branch (`main`) gains an un-approved `post-merge` after
    // `feature` branched off, so the gate — reading the feature worktree —
    // never sees it. The rebase will bring this `.config/wt.toml` into the
    // feature worktree before the executor runs.
    repo.write_project_config(&format!(
        r#"post-merge = "touch {}""#,
        injected.to_slash_lossy()
    ));
    repo.commit("inject post-merge on main");

    let output = repo
        .wt_command()
        .current_dir(&feature_wt)
        .args(["merge", "--yes"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt merge failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Wait for the control (post-merge ran), then hold the absence window for
    // the sibling pipeline before asserting it never ran.
    wait_for_file(&control);
    std::thread::sleep(SLEEP_FOR_ABSENCE_CHECK);
    assert!(
        !injected.exists(),
        "a post-merge that entered the invoking worktree's config only via the \
         rebase must not run — it was never in the frozen plan"
    );
}

/// `wt merge` reaches the same branch deletion `wt remove` does, so it needs the
/// same shared-branch guard.
///
/// This is the likeliest way to meet a `--force` duplicate: the branch has just
/// been merged, so it's integrated and nothing else would decline the delete —
/// and deleting it strands the duplicate at a null OID with an unresolvable
/// `HEAD`. A branch reaches two worktrees only through `git worktree add
/// --force`, which worktrunk never runs itself.
#[rstest]
fn test_merge_retains_branch_checked_out_in_another_worktree(mut repo: TestRepo) {
    let feature_wt = repo.add_feature();

    let dup = repo.root_path().parent().unwrap().join("repo.feature-dup");
    repo.run_git(&[
        "worktree",
        "add",
        "--force",
        dup.to_str().unwrap(),
        "feature",
    ]);

    let output = repo
        .wt_command()
        .args(["merge", "main", "--yes", "--no-hooks"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "merge should succeed:\n{stderr}");

    wait_for_worktree_removed(&feature_wt);

    let branch_exists = repo
        .git_command()
        .args(["show-ref", "--verify", "--quiet", "refs/heads/feature"])
        .run()
        .unwrap()
        .status
        .success();
    assert!(
        branch_exists,
        "branch must be retained while the duplicate still has it checked out:\n{stderr}",
    );

    assert!(
        repo.git_command()
            .args(["rev-parse", "--verify", "HEAD"])
            .current_dir(&dup)
            .run()
            .unwrap()
            .status
            .success(),
        "the duplicate must resolve HEAD to a commit, not a deleted branch:\n{stderr}",
    );

    assert!(
        stderr.contains("retained") && stderr.contains("still checked out"),
        "output should explain the branch was retained:\n{stderr}",
    );
}

/// The final ref lookup detects concurrent changes after the target ref and
/// worktree have moved. Its failure must retain that completed work for both
/// standalone push and the composing merge command, for either push strategy.
#[cfg(unix)]
#[rstest]
#[case::push_ff(false, false)]
#[case::push_no_ff(false, true)]
#[case::merge_ff(true, false)]
#[case::merge_no_ff(true, true)]
fn json_retains_target_advance_after_post_sync_lookup_failure(
    mut repo: TestRepo,
    #[case] merge: bool,
    #[case] no_ff: bool,
) {
    use std::os::unix::fs::PermissionsExt;

    let feature = repo.add_feature();
    let before = repo.git_output(&["rev-parse", "main"]);
    let source = repo.git_output(&["rev-parse", "feature"]);
    assert_ne!(before, source);
    assert!(!repo.root_path().join("feature.txt").exists());

    let wrapper = crate::common::test_tempdir();
    let synced = wrapper.path().join("synced");
    let script = r#"#!/bin/sh
if [ "$1 $2" = 'rev-parse refs/heads/main' ] && [ -f "$WORKTRUNK_TEST_SYNCED" ]; then
  echo 'injected post-sync lookup failure' >&2
  exit 71
fi
if [ "$3" = 'read-tree' ]; then
  "$WORKTRUNK_TEST_REAL_GIT" "$@" || exit $?
  : > "$WORKTRUNK_TEST_SYNCED"
  exit 0
fi
exec "$WORKTRUNK_TEST_REAL_GIT" "$@"
"#;
    let wrapper_git = wrapper.path().join("git");
    fs::write(&wrapper_git, script).unwrap();
    fs::set_permissions(&wrapper_git, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = repo.wt_command();
    prepend_path(&mut command, wrapper.path());
    command
        .current_dir(&feature)
        .env("WORKTRUNK_TEST_REAL_GIT", which::which("git").unwrap())
        .env("WORKTRUNK_TEST_SYNCED", &synced);
    if merge {
        command.args([
            "merge",
            "main",
            "--no-commit",
            "--no-squash",
            "--no-rebase",
            "--no-remove",
            "--no-hooks",
            "--yes",
        ]);
    } else {
        command.args(["step", "push", "main"]);
    }
    command.arg("--format=json");
    if no_ff {
        command.arg("--no-ff");
    }
    let output = command.output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(synced.exists(), "the real worktree sync must have run");
    assert!(String::from_utf8_lossy(&output.stderr).contains("injected post-sync lookup failure"));
    let after = repo.git_output(&["rev-parse", "main"]);
    assert_ne!(after, before);
    assert_eq!(
        fs::read_to_string(repo.root_path().join("feature.txt")).unwrap(),
        "feature content"
    );
    if no_ff {
        assert_eq!(repo.git_output(&["rev-parse", "main^1"]), before);
        assert_eq!(repo.git_output(&["rev-parse", "main^2"]), source);
    } else {
        assert_eq!(after, source);
    }
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    if merge {
        assert_eq!(result["merged"], true, "{result}");
        assert_eq!(result["removed"], serde_json::Value::Null, "{result}");
    } else {
        assert_eq!(result["target"], "main");
        assert_eq!(result["commits"], 1);
        assert_eq!(
            result["outcome"],
            if no_ff {
                "merge_commit"
            } else {
                "fast_forwarded"
            }
        );
        if no_ff {
            assert_eq!(result["merge_sha"], after);
        }
    }
}
