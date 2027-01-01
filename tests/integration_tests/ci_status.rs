//! Tests for CI status detection and parsing
//!
//! These tests verify that the CI status parsing code correctly handles
//! JSON responses from GitHub (gh) and GitLab (glab) CLI tools.

use crate::common::{
    TestRepo, make_snapshot_cmd,
    mock_commands::{MockConfig, MockResponse, mock_calls},
    repo, setup_push_tracking, setup_snapshot_settings, wt_command,
};
use ansi_str::AnsiStr;
use insta_cmd::assert_cmd_snapshot;
use rstest::rstest;
use std::path::Path;
use std::process::Command;

/// Get the HEAD commit SHA for a branch
fn branch_sha(repo: &TestRepo, branch: &str) -> String {
    repo.git_output(&["rev-parse", branch])
}

/// Set up push tracking for all branches so `push_remote_url()` resolves a
/// push destination.
fn setup_tracking_for_all_branches(repo: &TestRepo, remote: &str) {
    for branch in ["feature", "feature-a", "feature-b", "feature-c", "main"] {
        setup_push_tracking(repo, branch, remote);
    }
}

/// Helper to run a CI status test with the given mock data
fn run_ci_status_test(repo: &mut TestRepo, snapshot_name: &str, pr_json: &str) {
    repo.setup_mock_gh_with_ci_data(pr_json);

    let settings = setup_snapshot_settings(repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        assert_cmd_snapshot!(snapshot_name, cmd);
    });
}

/// Setup mock `gh` with configurable `pr list` and `api repos/.../check-runs`
/// responses.
fn setup_mock_gh_with_api_data(
    repo: &TestRepo,
    pr_json: &str,
    api_responses: &[(&str, &str)],
) -> std::path::PathBuf {
    let mock_bin = repo.root_path().join("mock-bin");
    std::fs::create_dir_all(&mock_bin).unwrap();

    let mut gh = MockConfig::new("gh")
        .version("gh version 2.0.0 (mock)")
        .command("auth token", MockResponse::exit(0))
        .command("pr list", MockResponse::output(pr_json));

    for (command, response) in api_responses {
        gh = gh.command(command, MockResponse::output(response));
    }

    gh.command("_default", MockResponse::exit(1))
        .write(&mock_bin);
    MockConfig::new("glab")
        .version("glab version 1.0.0 (mock)")
        .command("_default", MockResponse::exit(1))
        .write(&mock_bin);

    mock_bin
}

/// Configure command environment for local gh/glab mocks.
fn configure_mock_ci_env(cmd: &mut Command, mock_bin: &Path) {
    cmd.env("WORKTRUNK_TEST_MOCK_CONFIG_DIR", mock_bin);
    crate::common::prepend_path(cmd, mock_bin);
}

/// Setup a repo with GitHub remote and feature worktree, returns head SHA
fn setup_github_repo_with_feature(repo: &mut TestRepo) -> String {
    // Set origin URL (origin already exists from fixture, just update URL)
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://github.com/test-owner/test-repo.git",
    ]);
    repo.add_worktree("feature");
    setup_tracking_for_all_branches(repo, "origin");
    branch_sha(repo, "feature")
}

// =============================================================================
// PR conflict status
// =============================================================================

#[rstest]
fn test_list_full_with_github_pr_conflicts(mut repo: TestRepo) {
    let head_sha = setup_github_repo_with_feature(&mut repo);

    let pr_json = format!(
        r#"[{{
        "number": 1,
        "headRefOid": "{}",
        "mergeStateStatus": "DIRTY",
        "statusCheckRollup": [
            {{"status": "COMPLETED", "conclusion": "SUCCESS"}}
        ],
        "url": "https://github.com/test-owner/test-repo/pull/1",
        "headRepositoryOwner": {{"login": "test-owner"}}
    }}]"#,
        head_sha
    );

    run_ci_status_test(&mut repo, "github_pr_conflicts", &pr_json);
}

#[rstest]
fn test_list_full_json_ci_repo_from_pr_url(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");
    let head_sha = setup_github_repo_with_feature(&mut repo);

    let pr_json = format!(
        r#"[{{
        "headRefOid": "{}",
        "mergeStateStatus": "CLEAN",
        "statusCheckRollup": [
            {{"status": "COMPLETED", "conclusion": "SUCCESS"}}
        ],
        "url": "https://github.com/upstream/test-repo/pull/1",
        "headRepositoryOwner": {{"login": "test-owner"}}
    }}]"#,
        head_sha
    );
    repo.setup_mock_gh_with_ci_data(&pr_json);

    let mut cmd = repo.wt_command();
    cmd.args(["list", "--full", "--format=json"]);
    repo.configure_mock_commands(&mut cmd);
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "wt list --full --format=json should succeed\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let rows: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let row = rows
        .iter()
        .find(|row| row["branch"].as_str() == Some("feature"))
        .expect("feature row should be present");
    let ci = &row["ci"];
    assert_eq!(
        ci["repo_url"].as_str(),
        Some("https://github.com/upstream/test-repo")
    );
    assert_eq!(
        ci["repo"]["url"].as_str(),
        Some("https://github.com/upstream/test-repo")
    );
    assert_eq!(ci["repo"]["provider"].as_str(), Some("github"));
    assert_eq!(ci["repo"]["host"].as_str(), Some("github.com"));
    assert_eq!(ci["repo"]["owner"].as_str(), Some("upstream"));
    assert_eq!(ci["repo"]["name"].as_str(), Some("test-repo"));
    assert!(
        ci["repo"].get("remote").is_none(),
        "ci.repo should not include the local remote name"
    );
}

#[rstest]
fn test_list_full_json_ci_repo_uses_configured_provider_for_opaque_host(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://git.company.com/test-owner/test-repo.git",
    ]);
    repo.write_project_config("[forge]\nplatform = \"github\"\n");
    repo.add_worktree("feature");
    setup_tracking_for_all_branches(&repo, "origin");
    let head_sha = branch_sha(&repo, "feature");

    let pr_json = format!(
        r#"[{{
        "headRefOid": "{}",
        "mergeStateStatus": "CLEAN",
        "statusCheckRollup": [
            {{"status": "COMPLETED", "conclusion": "SUCCESS"}}
        ],
        "url": "https://git.company.com/test-owner/test-repo/pull/1",
        "headRepositoryOwner": {{"login": "test-owner"}}
    }}]"#,
        head_sha
    );
    repo.setup_mock_gh_with_ci_data(&pr_json);

    let mut cmd = repo.wt_command();
    cmd.args(["list", "--full", "--format=json"]);
    repo.configure_mock_commands(&mut cmd);
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "wt list --full --format=json should succeed\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let rows: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let row = rows
        .iter()
        .find(|row| row["branch"].as_str() == Some("feature"))
        .expect("feature row should be present");
    assert_eq!(row["repo"]["provider"].as_str(), Some("github"));
    assert_eq!(row["repo"]["host"].as_str(), Some("git.company.com"));

    let ci = &row["ci"];
    assert_eq!(
        ci["repo_url"].as_str(),
        Some("https://git.company.com/test-owner/test-repo")
    );
    assert_eq!(
        ci["repo"]["url"].as_str(),
        Some("https://git.company.com/test-owner/test-repo")
    );
    assert_eq!(ci["repo"]["provider"].as_str(), Some("github"));
    assert_eq!(ci["repo"]["host"].as_str(), Some("git.company.com"));
    assert_eq!(ci["repo"]["owner"].as_str(), Some("test-owner"));
    assert_eq!(ci["repo"]["name"].as_str(), Some("test-repo"));
}

// =============================================================================
// Review state
// =============================================================================

#[rstest]
fn test_list_full_with_github_changes_requested(mut repo: TestRepo) {
    let head_sha = setup_github_repo_with_feature(&mut repo);

    let pr_json = format!(
        r#"[{{
        "number": 1,
        "headRefOid": "{}",
        "mergeStateStatus": "CLEAN",
        "statusCheckRollup": [
            {{"status": "COMPLETED", "conclusion": "SUCCESS"}}
        ],
        "url": "https://github.com/test-owner/test-repo/pull/1",
        "headRepositoryOwner": {{"login": "test-owner"}},
        "reviewDecision": "CHANGES_REQUESTED",
        "isDraft": false
    }}]"#,
        head_sha
    );

    run_ci_status_test(&mut repo, "github_pr_changes_requested", &pr_json);
}

// =============================================================================
// Special case tests (unique scenarios that don't fit parameterization)
// =============================================================================

#[rstest]
fn test_list_full_with_stale_pr(mut repo: TestRepo) {
    setup_github_repo_with_feature(&mut repo);

    // Make additional commit locally (not pushed)
    let worktree_path = repo.worktrees.get("feature").unwrap().clone();
    std::fs::write(worktree_path.join("new_file.txt"), "new content").unwrap();
    repo.stage_all(&worktree_path);
    repo.run_git_in(&worktree_path, &["commit", "-m", "Local commit"]);

    // PR HEAD differs from local HEAD - simulates stale PR
    let pr_json = r#"[{
        "number": 1,
        "headRefOid": "old_sha_from_before_local_commit",
        "mergeStateStatus": "CLEAN",
        "statusCheckRollup": [
            {"status": "COMPLETED", "conclusion": "SUCCESS"}
        ],
        "url": "https://github.com/test-owner/test-repo/pull/1",
        "headRepositoryOwner": {"login": "test-owner"}
    }]"#;

    run_ci_status_test(&mut repo, "stale_pr", pr_json);
}

#[rstest]
fn test_list_full_filters_by_repo_owner(mut repo: TestRepo) {
    // Use different org name
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://github.com/my-org/test-repo.git",
    ]);
    repo.add_worktree("feature");
    setup_tracking_for_all_branches(&repo, "origin");
    let head_sha = branch_sha(&repo, "feature");

    // Multiple PRs - only one from our org (should filter to my-org's PR)
    let pr_json = format!(
        r#"[
        {{
            "number": 99,
            "headRefOid": "wrong_sha",
            "mergeStateStatus": "CLEAN",
            "statusCheckRollup": [{{"status": "COMPLETED", "conclusion": "FAILURE"}}],
            "url": "https://github.com/other-org/test-repo/pull/99",
            "headRepositoryOwner": {{"login": "other-org"}}
        }},
        {{
            "number": 1,
            "headRefOid": "{}",
            "mergeStateStatus": "CLEAN",
            "statusCheckRollup": [{{"status": "COMPLETED", "conclusion": "SUCCESS"}}],
            "url": "https://github.com/my-org/test-repo/pull/1",
            "headRepositoryOwner": {{"login": "my-org"}}
        }}
    ]"#,
        head_sha
    );

    run_ci_status_test(&mut repo, "filters_by_repo_owner", &pr_json);
}

#[rstest]
fn test_list_full_with_configured_platform_github(mut repo: TestRepo) {
    // Set a non-GitHub remote (bitbucket) as origin - platform won't be auto-detected
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://bitbucket.org/test-owner/test-repo.git",
    ]);

    // Add a GitHub remote for PR detection (the configured platform still needs a
    // GitHub remote to determine which repo's PRs to check)
    repo.run_git(&[
        "remote",
        "add",
        "github",
        "https://github.com/test-owner/test-repo.git",
    ]);

    // Set the platform explicitly in project config
    repo.write_project_config(
        r#"
[forge]
platform = "github"
"#,
    );

    // Create a feature branch with tracking to the github remote
    repo.add_worktree("feature");
    setup_tracking_for_all_branches(&repo, "github");

    // Get actual commit SHA
    let head_sha = branch_sha(&repo, "feature");

    // Setup mock gh with PR data - this should work because the platform is set to github
    let pr_json = format!(
        r#"[{{
        "number": 1,
        "headRefOid": "{}",
        "mergeStateStatus": "CLEAN",
        "statusCheckRollup": [
            {{"status": "COMPLETED", "conclusion": "SUCCESS"}}
        ],
        "url": "https://github.com/test-owner/test-repo/pull/1",
        "headRepositoryOwner": {{"login": "test-owner"}}
    }}]"#,
        head_sha
    );
    repo.setup_mock_gh_with_ci_data(&pr_json);

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        // The configured platform should force GitHub detection even with a bitbucket remote
        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_full_with_gitlab_remote(mut repo: TestRepo) {
    // Set GitLab remote URL so the GitLab platform is detected
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://gitlab.example.com/test-owner/test-repo.git",
    ]);

    // Create a feature branch
    repo.add_worktree("feature");

    // No mock glab setup - this tests the hint path when glab isn't available

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
        // Don't configure mocks - we want to test the "no CI tool" hint path
        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_full_with_gitea_forge_platform(mut repo: TestRepo) {
    // `forge.platform = "gitea"` resolves to the (experimental) Gitea CI
    // backend, but without `tea` installed there's nothing to show — CI stays
    // blank, and `wt list` must not warn that the value is "invalid". (Gitea CI
    // detection with a mocked `tea` is covered by the `gitea_*` tests below.)
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://gitea.example.com/test-owner/test-repo.git",
    ]);
    repo.write_project_config("[forge]\nplatform = \"gitea\"\n");

    repo.add_worktree("feature");

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_full_with_invalid_configured_platform(mut repo: TestRepo) {
    // Set GitHub remote URL
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://github.com/test-owner/test-repo.git",
    ]);

    // Set an invalid platform value - should warn and fall back to URL detection
    repo.write_project_config(
        r#"
[forge]
platform = "invalid_platform"
"#,
    );

    // Create a feature branch with tracking
    repo.add_worktree("feature");
    setup_tracking_for_all_branches(&repo, "origin");
    let head_sha = branch_sha(&repo, "feature");

    // Setup mock gh - platform should fall back to GitHub via URL detection
    let pr_json = format!(
        r#"[{{
        "number": 1,
        "headRefOid": "{}",
        "mergeStateStatus": "CLEAN",
        "statusCheckRollup": [
            {{"status": "COMPLETED", "conclusion": "SUCCESS"}}
        ],
        "url": "https://github.com/test-owner/test-repo/pull/1",
        "headRepositoryOwner": {{"login": "test-owner"}}
    }}]"#,
        head_sha
    );
    repo.setup_mock_gh_with_ci_data(&pr_json);

    let mut settings = setup_snapshot_settings(&repo);
    // Normalize worker thread ID prefix in log output (e.g., [n], [z], [A] -> [W]).
    // `label_for_thread_index` emits `0`, `a`-`z`, `A`-`Z`, and `?` (the latter
    // for thread IDs above 52, which appear on high-core machines where the
    // rayon pools span enough threads); the filter covers the whole alphabet.
    settings.add_filter(r"\[[a-zA-Z0-9?]\]", "[W]");
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        // The snapshot asserts on the `log::warn!` diagnostic for the
        // invalid platform value, which is suppressed at the default
        // baseline filter (`-v 0` → Off). Opt this test into Warn-level
        // logging via `RUST_LOG`, which `logging::init` merges with the
        // verbose flag via `tracing_subscriber::EnvFilter` (env wins
        // when set).
        cmd.env("RUST_LOG", "warn");
        // Invalid platform should fall back to URL detection (GitHub)
        assert_cmd_snapshot!(cmd);
    });
}

// =============================================================================
// GitLab MR status tests
// =============================================================================

/// Helper to run a GitLab CI status test with the given mock data
fn run_gitlab_ci_status_test(
    repo: &mut TestRepo,
    snapshot_name: &str,
    mr_json: &str,
    project_id: Option<u64>,
) {
    repo.setup_mock_glab_with_ci_data(mr_json, project_id);

    let settings = setup_snapshot_settings(repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        assert_cmd_snapshot!(snapshot_name, cmd);
    });
}

/// Setup a repo with GitLab remote and feature worktree, returns head SHA
fn setup_gitlab_repo_with_feature(repo: &mut TestRepo) -> String {
    // Set origin URL (origin already exists from fixture, just update URL)
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://gitlab.com/test-group/test-project.git",
    ]);
    repo.add_worktree("feature");
    setup_tracking_for_all_branches(repo, "origin");
    branch_sha(repo, "feature")
}

#[rstest]
fn test_list_full_with_gitlab_mr_conflicts(mut repo: TestRepo) {
    let head_sha = setup_gitlab_repo_with_feature(&mut repo);

    let mr_json = format!(
        r#"[{{
        "iid": 1,
        "sha": "{}",
        "has_conflicts": true,
        "detailed_merge_status": null,
        "head_pipeline": {{"status": "success"}},
        "source_project_id": 12345,
        "web_url": "https://gitlab.com/test-group/test-project/-/merge_requests/1"
    }}]"#,
        head_sha
    );

    run_gitlab_ci_status_test(&mut repo, "gitlab_mr_conflicts", &mr_json, Some(12345));
}

/// A conflicted MR shows conflicts from its `glab mr list` entry alone, so it
/// costs no `glab mr view` for a pipeline status nobody reads.
#[rstest]
fn test_gitlab_mr_conflicts_skip_mr_view(mut repo: TestRepo) {
    let head_sha = setup_gitlab_repo_with_feature(&mut repo);

    let mr_json = format!(
        r#"[{{
        "iid": 1,
        "sha": "{head_sha}",
        "has_conflicts": true,
        "detailed_merge_status": null,
        "head_pipeline": {{"status": "success"}},
        "source_project_id": 12345,
        "web_url": "https://gitlab.com/test-group/test-project/-/merge_requests/1"
    }}]"#
    );
    repo.setup_mock_glab_with_ci_data(&mr_json, Some(12345));

    let call_log = worktrunk::testing::tempdir().unwrap();
    let mut cmd = repo.wt_command();
    cmd.args(["list", "--full"]);
    repo.configure_mock_commands(&mut cmd);
    cmd.env("WORKTRUNK_TEST_MOCK_CALL_LOG_DIR", call_log.path());
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "wt list --full should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let calls = mock_calls(call_log.path(), "glab");
    assert!(
        calls.iter().any(|call| call.starts_with("mr list")),
        "the MR must be found, else the check below proves nothing. calls: {calls:#?}"
    );
    assert!(
        !calls.iter().any(|call| call.starts_with("mr view")),
        "calls: {calls:#?}"
    );
}

#[rstest]
fn test_list_full_with_gitlab_stale_mr(mut repo: TestRepo) {
    setup_gitlab_repo_with_feature(&mut repo);

    // Make additional commit locally (not pushed)
    let worktree_path = repo.worktrees.get("feature").unwrap().clone();
    std::fs::write(worktree_path.join("new_file.txt"), "new content").unwrap();
    repo.stage_all(&worktree_path);
    repo.run_git_in(&worktree_path, &["commit", "-m", "Local commit"]);

    // MR HEAD differs from local HEAD - simulates stale MR
    let mr_json = r#"[{
        "iid": 1,
        "sha": "old_sha_from_before_local_commit",
        "has_conflicts": false,
        "detailed_merge_status": null,
        "head_pipeline": {"status": "success"},
        "source_project_id": 12345,
        "web_url": "https://gitlab.com/test-group/test-project/-/merge_requests/1"
    }]"#;

    run_gitlab_ci_status_test(&mut repo, "gitlab_stale_mr", mr_json, Some(12345));
}

#[rstest]
fn test_list_full_with_gitlab_filters_by_project_id(mut repo: TestRepo) {
    // Use a specific project for our repo
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://gitlab.com/my-group/my-project.git",
    ]);
    repo.add_worktree("feature");
    setup_tracking_for_all_branches(&repo, "origin");
    let head_sha = branch_sha(&repo, "feature");

    // Multiple MRs - only one from our project (should filter to project 99999)
    // The "other" MR is listed first to prove filtering works (not just taking first element)
    let mr_json = format!(
        r#"[
        {{
            "iid": 99,
            "sha": "wrong_sha",
            "has_conflicts": false,
            "detailed_merge_status": null,
            "head_pipeline": {{"status": "failed"}},
            "source_project_id": 11111,
            "web_url": "https://gitlab.com/other-group/other-project/-/merge_requests/99"
        }},
        {{
            "iid": 1,
            "sha": "{}",
            "has_conflicts": false,
            "detailed_merge_status": null,
            "head_pipeline": {{"status": "success"}},
            "source_project_id": 99999,
            "web_url": "https://gitlab.com/my-group/my-project/-/merge_requests/1"
        }}
    ]"#,
        head_sha
    );

    run_gitlab_ci_status_test(
        &mut repo,
        "gitlab_filters_by_project_id",
        &mr_json,
        Some(99999),
    );
}

/// `glab repo view` answers a repo-level question over the GitLab API, but MR
/// detection runs once per row — so a table of N worktrees used to spend N
/// round trips resolving one constant, on a command that cannot finish until
/// every row's task returns. Assert the spawn count, not the rendering: the
/// table looks identical either way.
#[rstest]
fn test_gitlab_project_id_resolved_once_per_command(mut repo: TestRepo) {
    let head_sha = setup_gitlab_repo_with_feature(&mut repo);

    let mr_json = format!(
        r#"[{{
        "iid": 1,
        "sha": "{}",
        "has_conflicts": false,
        "detailed_merge_status": null,
        "head_pipeline": {{"status": "success"}},
        "source_project_id": 12345,
        "web_url": "https://gitlab.com/test-group/test-project/-/merge_requests/1"
    }}]"#,
        head_sha
    );
    repo.setup_mock_glab_with_ci_data(&mr_json, Some(12345));

    // Outside the repo under test, so the log can't dirty the working tree the
    // command is inspecting.
    let call_log = worktrunk::testing::tempdir().unwrap();
    let mut cmd = repo.wt_command();
    cmd.args(["list", "--full"]);
    repo.configure_mock_commands(&mut cmd);
    cmd.env("WORKTRUNK_TEST_MOCK_CALL_LOG_DIR", call_log.path());
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "wt list --full should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let calls = mock_calls(call_log.path(), "glab");
    let repo_views: Vec<_> = calls
        .iter()
        .filter(|call| call.starts_with("repo view"))
        .collect();
    // More than one row reached MR detection, so a per-row lookup would show up
    // as more than one `repo view`.
    let mr_lists = calls
        .iter()
        .filter(|call| call.starts_with("mr list"))
        .count();
    assert!(
        mr_lists > 1,
        "the fixture must exercise several rows, else the count below proves nothing. calls: {calls:#?}"
    );
    assert_eq!(
        repo_views.len(),
        1,
        "the project ID is repo-level, so it costs exactly one `glab repo view` however many rows ask for it. calls: {calls:#?}"
    );
}

/// A PR's head is a branch on the forge, so a never-pushed local branch can't
/// head one and costs no `gh pr list`. A missing `refs/remotes/` copy shows a
/// branch was never pushed only where a push would have recorded one: a URL
/// push remote (a fork's PR checked out with `gh pr checkout`) records nothing,
/// and a single-branch clone's remote records only the branch it cloned, so
/// branches pushing to either are still asked about. Assert the spawns, not
/// the rendering: an unpushed branch shows no CI either way.
#[rstest]
fn test_pr_lookup_skips_branches_on_no_remote(mut repo: TestRepo) {
    setup_github_repo_with_feature(&mut repo);
    repo.add_worktree("local-only");
    repo.add_worktree("fork-pr");
    repo.run_git(&[
        "config",
        "branch.fork-pr.pushremote",
        "https://github.com/fork-owner/test-repo.git",
    ]);
    // A remote fetched the way `git clone --single-branch` sets it up.
    repo.add_worktree("narrow-pushed");
    repo.run_git(&[
        "remote",
        "add",
        "-t",
        "main",
        "narrow",
        "https://github.com/test-owner/test-repo.git",
    ]);
    repo.run_git(&["config", "branch.narrow-pushed.pushremote", "narrow"]);
    repo.setup_mock_gh_with_ci_data("[]");

    let call_log = worktrunk::testing::tempdir().unwrap();
    let mut cmd = repo.wt_command();
    cmd.args(["list", "--full"]);
    repo.configure_mock_commands(&mut cmd);
    cmd.env("WORKTRUNK_TEST_MOCK_CALL_LOG_DIR", call_log.path());
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "wt list --full should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let calls = mock_calls(call_log.path(), "gh");
    let asked = |branch: &str| {
        calls
            .iter()
            .any(|call| call.starts_with(&format!("pr list --head {branch} ")))
    };
    assert!(
        asked("feature"),
        "a pushed branch is asked about. calls: {calls:#?}"
    );
    assert!(
        asked("fork-pr"),
        "a URL push remote is asked about. calls: {calls:#?}"
    );
    assert!(
        asked("narrow-pushed"),
        "a push remote that records no refs for the branch is asked about. calls: {calls:#?}"
    );
    assert!(
        !asked("local-only"),
        "a never-pushed branch is skipped. calls: {calls:#?}"
    );
}

// =============================================================================
// GitLab project ID edge cases (PR #846 panic prevention)
// =============================================================================

/// A branch that pushes to a fork resolves its GitLab project from that push
/// remote, not from the project `glab` infers for the clone. Non-interactive
/// `glab` picks the first remote by name (`upstream`, `gitlab`, `origin`,
/// then the rest), so here it would answer with the upstream project and the
/// fork's MR, whose `source_project_id` is the fork's, would be filtered out.
/// A branch with no MR asks for the fork's pipelines, where GitLab runs them.
#[rstest]
fn test_list_full_with_gitlab_fork_pushremote(mut repo: TestRepo) {
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://gitlab.com/upstream-group/test-project.git",
    ]);
    repo.run_git(&[
        "remote",
        "add",
        "fork",
        "https://gitlab.com/fork-group/test-project.git",
    ]);
    repo.add_worktree("feature");
    setup_tracking_for_all_branches(&repo, "origin");
    repo.run_git(&["config", "branch.feature.pushremote", "fork"]);
    repo.run_git(&["update-ref", "refs/remotes/fork/feature", "feature"]);
    let head_sha = branch_sha(&repo, "feature");

    let mr_json = format!(
        r#"[{{
        "iid": 7,
        "sha": "{head_sha}",
        "has_conflicts": false,
        "detailed_merge_status": "mergeable",
        "source_project_id": 200,
        "web_url": "https://gitlab.com/upstream-group/test-project/-/merge_requests/7"
    }}]"#
    );
    let mr_view_json =
        format!(r#"{{"iid": 7, "sha": "{head_sha}", "head_pipeline": {{"status": "success"}}}}"#);
    let mock_bin = repo.root_path().join("mock-bin");
    std::fs::create_dir_all(&mock_bin).unwrap();
    let run = |mr_list: &str| {
        MockConfig::new("glab")
            .version("glab version 1.0.0 (mock)")
            .command("config get token", MockResponse::output("glpat-mock"))
            .command("mr list", MockResponse::output(mr_list))
            .command("mr view 7", MockResponse::output(&mr_view_json))
            // The project `glab` infers from the clone's remotes.
            .command("repo view", MockResponse::output(r#"{"id": 100}"#))
            .command(
                "repo view https://gitlab.com/fork-group/test-project",
                MockResponse::output(r#"{"id": 200}"#),
            )
            .command("ci", MockResponse::output("[]"))
            .write(&mock_bin);
        MockConfig::new("gh")
            .command("_default", MockResponse::exit(1))
            .write(&mock_bin);

        let call_log = worktrunk::testing::tempdir().unwrap();
        let mut cmd = repo.wt_command();
        cmd.args(["list", "--full", "--format=json"]);
        configure_mock_ci_env(&mut cmd, &mock_bin);
        cmd.env("WORKTRUNK_TEST_MOCK_CALL_LOG_DIR", call_log.path());
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "wt list --full should succeed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let rows: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let feature = rows["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["branch"] == "feature")
            .unwrap()
            .clone();
        (feature, mock_calls(call_log.path(), "glab"))
    };

    let (feature, _) = run(&mr_json);
    assert_eq!(
        feature["pr"]["url"], "https://gitlab.com/upstream-group/test-project/-/merge_requests/7",
        "the fork's MR should be matched by the fork's project ID. row: {feature:#}"
    );

    // Drop the cached MR so the second run has to look again.
    let mut clear = repo.wt_command();
    clear.args(["config", "state", "cache", "clear"]);
    assert!(clear.output().unwrap().status.success());
    let (_, calls) = run("[]");
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("ci list --ref feature ")
                && call.contains("-R https://gitlab.com/fork-group/test-project")),
        "a fork branch's pipelines should be read from the fork project. calls: {calls:#?}"
    );
}

/// Test that single MR without project ID works (unambiguous case).
///
/// When `glab repo view` fails to return a project ID but there's only one MR,
/// we can safely use it since there's no ambiguity.
#[rstest]
fn test_list_full_with_gitlab_single_mr_no_project_id(mut repo: TestRepo) {
    let head_sha = setup_gitlab_repo_with_feature(&mut repo);

    // Single MR - should work even without project ID to filter by
    let mr_json = format!(
        r#"[{{
        "iid": 1,
        "sha": "{}",
        "has_conflicts": false,
        "detailed_merge_status": null,
        "head_pipeline": {{"status": "success"}},
        "source_project_id": 12345,
        "web_url": "https://gitlab.com/test-group/test-project/-/merge_requests/1"
    }}]"#,
        head_sha
    );

    // Pass None for project_id to trigger "no project ID" path
    run_gitlab_ci_status_test(&mut repo, "gitlab_single_mr_no_project_id", &mr_json, None);
}

/// Test that empty MR list without project ID returns None gracefully.
///
/// When no MRs are found and we don't have a project ID, the code should
/// return None without panicking. This falls through to pipeline detection.
#[rstest]
fn test_list_full_with_gitlab_empty_mr_list_no_project_id(mut repo: TestRepo) {
    setup_gitlab_repo_with_feature(&mut repo);

    // Empty MR list + no project ID -> falls through to pipeline check
    run_gitlab_ci_status_test(
        &mut repo,
        "gitlab_empty_mr_list_no_project_id",
        "[]", // Empty MR list
        None, // No project ID
    );
}

/// Test that multiple MRs without project ID are skipped (ambiguous case).
///
/// When there are multiple MRs with the same branch name and we can't determine
/// which project we're in, we skip CI detection rather than showing the wrong one.
/// This falls through to pipeline detection via `glab ci list`.
#[rstest]
fn test_list_full_with_gitlab_multiple_mrs_no_project_id(mut repo: TestRepo) {
    let head_sha = setup_gitlab_repo_with_feature(&mut repo);

    // Multiple MRs from different projects - ambiguous without project ID
    let mr_json = format!(
        r#"[
        {{
            "iid": 1,
            "sha": "{}",
            "has_conflicts": false,
            "detailed_merge_status": null,
            "head_pipeline": {{"status": "failed"}},
            "source_project_id": 11111,
            "web_url": "https://gitlab.com/org-a/project/-/merge_requests/1"
        }},
        {{
            "iid": 2,
            "sha": "{}",
            "has_conflicts": false,
            "detailed_merge_status": null,
            "head_pipeline": {{"status": "success"}},
            "source_project_id": 22222,
            "web_url": "https://gitlab.com/org-b/project/-/merge_requests/2"
        }}
    ]"#,
        head_sha, head_sha
    );

    // Pass None for project_id - should skip MR detection due to ambiguity
    // and fall through to pipeline detection (which will show NoCI since
    // our mock returns empty pipeline list)
    run_gitlab_ci_status_test(
        &mut repo,
        "gitlab_multiple_mrs_no_project_id",
        &mr_json,
        None,
    );
}

// =============================================================================
// URL-based pushremote tests (gh pr checkout scenario)
// =============================================================================

/// Test that CI status works when pushremote is a URL instead of a remote name.
///
/// This simulates the `gh pr checkout` scenario where git sets:
/// - branch.<name>.pushremote = https://github.com/fork-owner/repo.git (a URL)
/// - branch.<name>.merge = refs/pull/123/head (a PR ref)
///
/// Git's @{push} syntax fails when the push remote is a URL, so
/// `push_remote_url()` reads `%(push:remotename)`, which returns the URL directly.
#[rstest]
fn test_list_full_with_url_based_pushremote(mut repo: TestRepo) {
    // Set origin URL (the upstream repo where PRs are opened)
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://github.com/upstream-owner/test-repo.git",
    ]);
    repo.add_worktree("feature");
    let head_sha = branch_sha(&repo, "feature");

    // Simulate `gh pr checkout` behavior:
    // - Sets pushremote to the fork URL (not a remote name)
    // - Sets merge to a PR ref (not a normal branch ref)
    repo.run_git(&[
        "config",
        "branch.feature.pushremote",
        "https://github.com/fork-owner/test-repo.git", // URL, not remote name
    ]);
    repo.run_git(&[
        "config",
        "branch.feature.merge",
        "refs/pull/123/head", // PR ref, not branch ref
    ]);

    // The PR comes from the fork owner (matches pushremote URL)
    let pr_json = format!(
        r#"[{{
        "number": 1,
        "headRefOid": "{}",
        "mergeStateStatus": "CLEAN",
        "statusCheckRollup": [
            {{"status": "COMPLETED", "conclusion": "SUCCESS"}}
        ],
        "url": "https://github.com/upstream-owner/test-repo/pull/123",
        "headRepositoryOwner": {{"login": "fork-owner"}}
    }}]"#,
        head_sha
    );

    run_ci_status_test(&mut repo, "url_based_pushremote", &pr_json);
}

/// When a branch has no PR yet, fallback check-runs detection should query the
/// branch's pushremote repository rather than the first GitHub remote in the
/// repo.
#[rstest]
fn test_list_full_with_branch_fallback_using_fork_pushremote(mut repo: TestRepo) {
    setup_github_repo_with_feature(&mut repo);

    let feature_a_sha = branch_sha(&repo, "feature-a");
    repo.run_git(&[
        "config",
        "branch.feature-a.pushremote",
        "https://github.com/fork-owner/test-repo.git",
    ]);

    let fork_checks = r#"[{"status":"COMPLETED","conclusion":"SUCCESS"}]"#;
    let mock_bin = setup_mock_gh_with_api_data(
        &repo,
        "[]",
        &[
            (
                &format!("api repos/test-owner/test-repo/commits/{feature_a_sha}/check-runs"),
                "[]",
            ),
            (
                &format!("api repos/fork-owner/test-repo/commits/{feature_a_sha}/check-runs"),
                fork_checks,
            ),
        ],
    );

    let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
    configure_mock_ci_env(&mut cmd, &mock_bin);
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "wt list should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout)
        .ansi_strip()
        .into_owned();
    let feature_a_line = stdout
        .lines()
        .find(|line| line.contains("feature-a"))
        .expect("expected feature-a line in wt list output");
    assert!(
        feature_a_line.contains("#"),
        "expected feature-a to show passed branch CI from the fork repo fallback\nstdout:\n{stdout}",
    );
}

/// A GitHub Enterprise remote: `gh pr list` takes its host from the remote, but `gh api` asks gh's default host unless told
/// otherwise, so a branch with no PR must look up its commit's check runs with
/// `--hostname <remote host>` when gh holds a login there. Without a login (an
/// SSH alias such as `github-personal`, #1790) gh's default host stays.
#[rstest]
#[case::authed_host(true)]
#[case::unauthed_host(false)]
fn test_list_full_commit_checks_pass_enterprise_hostname(
    mut repo: TestRepo,
    #[case] gh_authed: bool,
) {
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://github.example.com/test-owner/test-repo.git",
    ]);
    repo.add_worktree("feature");
    setup_tracking_for_all_branches(&repo, "origin");
    let head_sha = branch_sha(&repo, "feature");

    let mock_bin = setup_mock_gh_with_api_data(
        &repo,
        "[]",
        &[(
            &format!("api repos/test-owner/test-repo/commits/{head_sha}/check-runs"),
            "[]",
        )],
    );
    if !gh_authed {
        MockConfig::new("gh")
            .version("gh version 2.0.0 (mock)")
            .command("pr list", MockResponse::output("[]"))
            .command("api", MockResponse::output("[]"))
            .command("_default", MockResponse::exit(1))
            .write(&mock_bin);
    }

    let call_log = worktrunk::testing::tempdir().unwrap();
    let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
    configure_mock_ci_env(&mut cmd, &mock_bin);
    cmd.env("WORKTRUNK_TEST_MOCK_CALL_LOG_DIR", call_log.path());
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "wt list --full should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let calls = mock_calls(call_log.path(), "gh");
    let check_runs = format!("api repos/test-owner/test-repo/commits/{head_sha}/check-runs");
    let call = calls
        .iter()
        .find(|call| call.starts_with(&check_runs))
        .unwrap_or_else(|| panic!("feature's check runs are looked up. calls: {calls:#?}"));
    assert_eq!(
        call.contains("--hostname github.example.com"),
        gh_authed,
        "check-runs call: {call}"
    );
    // The login check runs once per host, not once per branch looked up.
    let logins = calls
        .iter()
        .filter(|call| call.starts_with("auth token"))
        .count();
    assert_eq!(logins, 1, "gh calls: {calls:#?}");
}

/// GitHub pages check runs at 30 by default, and a commit can carry more (a
/// matrix workflow), so the lookup asks for a full page of 100. A run beyond
/// the first 30 would otherwise go unseen, and the branch would read as passed
/// while that run was still going or had failed.
#[rstest]
fn test_list_full_commit_checks_request_full_page(mut repo: TestRepo) {
    let head_sha = setup_github_repo_with_feature(&mut repo);
    let check_runs = format!("api repos/test-owner/test-repo/commits/{head_sha}/check-runs");
    let mock_bin = setup_mock_gh_with_api_data(&repo, "[]", &[(&check_runs, "[]")]);

    let call_log = worktrunk::testing::tempdir().unwrap();
    let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
    configure_mock_ci_env(&mut cmd, &mock_bin);
    cmd.env("WORKTRUNK_TEST_MOCK_CALL_LOG_DIR", call_log.path());
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "wt list --full should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let calls = mock_calls(call_log.path(), "gh");
    let call = calls
        .iter()
        .find(|call| call.starts_with(&check_runs))
        .unwrap_or_else(|| panic!("feature's check runs are looked up. calls: {calls:#?}"));
    assert!(
        call.contains("--method GET -f per_page=100"),
        "check-runs call: {call}"
    );
}

/// A branch whose head is on no remote gets no lookup by commit SHA: the
/// forge has no such commit and answers with an error, which would otherwise
/// show the error indicator on ordinary unpushed work. A pushed branch against
/// the same failing lookup is the control.
#[rstest]
fn test_list_full_skips_commit_checks_for_unpushed_head(mut repo: TestRepo) {
    setup_github_repo_with_feature(&mut repo);
    // feature-a is one commit ahead of every remote-tracking ref.
    repo.run_git(&["update-ref", "refs/remotes/origin/feature-a", "feature-a~1"]);

    // No PRs, and every `gh api` check-runs lookup fails.
    let mock_bin = setup_mock_gh_with_api_data(&repo, "[]", &[]);

    let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
    configure_mock_ci_env(&mut cmd, &mock_bin);
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "wt list should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!list_line(&stdout, "feature-a").contains('⚠'), "{stdout}");
    assert!(list_line(&stdout, "feature-b").contains('⚠'), "{stdout}");
}

/// The `wt list --full` line for `branch`, ANSI-stripped.
fn list_line(stdout: &str, branch: &str) -> String {
    stdout
        .ansi_strip()
        .lines()
        .find(|line| line.contains(&format!(" {branch} ")))
        .unwrap_or_else(|| panic!("expected a {branch} line\nstdout:\n{stdout}"))
        .to_string()
}

/// A failed PR/MR list shows the error indicator whatever the CLI printed, here
/// an authentication failure that no retry would change — when the CLI holds a
/// login for the host. Without one, the cell stays blank: the user isn't using
/// that CLI here. `gh` reports a missing login with exit code 4; `glab` is asked
/// for a token for the remote's host.
#[rstest]
#[case::github(
    "gh",
    "pr list",
    "https://github.com/test-owner/test-repo.git",
    1,
    ("auth token", MockResponse::exit(0)),
    true
)]
#[case::github_logged_out(
    "gh",
    "pr list",
    "https://github.com/test-owner/test-repo.git",
    4,
    ("auth token", MockResponse::exit(0)),
    false
)]
#[case::gitlab(
    "glab",
    "mr list",
    "https://gitlab.com/test-group/test-project.git",
    1,
    ("config get token", MockResponse::output("glpat-mock")),
    true
)]
#[case::gitlab_logged_out(
    "glab",
    "mr list",
    "https://gitlab.com/test-group/test-project.git",
    1,
    ("config get token", MockResponse::output("")),
    false
)]
fn test_list_full_failed_pr_list(
    mut repo: TestRepo,
    #[case] tool: &str,
    #[case] list_command: &str,
    #[case] remote_url: &str,
    #[case] list_exit_code: i32,
    #[case] login: (&str, MockResponse),
    #[case] shows_error: bool,
) {
    repo.run_git(&["remote", "set-url", "origin", remote_url]);
    repo.add_worktree("feature");
    setup_tracking_for_all_branches(&repo, "origin");

    let mock_bin = repo.root_path().join("mock-bin");
    std::fs::create_dir_all(&mock_bin).unwrap();
    let (login_command, login_response) = login;
    MockConfig::new(tool)
        .version(&format!("{tool} version 2.0.0 (mock)"))
        .command(
            list_command,
            MockResponse::stderr("HTTP 401: Bad credentials").with_exit_code(list_exit_code),
        )
        .command(login_command, login_response)
        .command("_default", MockResponse::output("[]"))
        .write(&mock_bin);

    let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
    configure_mock_ci_env(&mut cmd, &mock_bin);
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "wt list should succeed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        list_line(&stdout, "feature").contains('⚠'),
        shows_error,
        "{stdout}"
    );
}

/// The Gitea commit-status lookup is by SHA too, so an unpushed head skips it
/// (the pushed `test_list_full_with_gitea_commit_status_tea_failure` is the
/// control: the same failing lookup shows the error indicator).
#[rstest]
fn test_list_full_gitea_skips_commit_status_for_unpushed_head(mut repo: TestRepo) {
    let head_sha = setup_gitea_repo_with_feature(&mut repo);
    repo.run_git(&["update-ref", "refs/remotes/origin/feature", "feature~1"]);
    repo.setup_mock_tea_commit_status_error(&head_sha, "Error: connection refused");

    let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
    repo.configure_mock_commands(&mut cmd);
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "wt list should succeed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!list_line(&stdout, "feature").contains('⚠'), "{stdout}");
}

// =============================================================================
// GitLab error path tests
// =============================================================================

/// Test that when `glab mr view` fails after finding an MR, we show error status (not NoCI).
#[rstest]
fn test_list_full_with_gitlab_mr_view_failure(mut repo: TestRepo) {
    let head_sha = setup_gitlab_repo_with_feature(&mut repo);

    // Set up mock where mr list succeeds but mr view fails
    let mr_list_json = format!(
        r#"[{{
        "iid": 1,
        "sha": "{}",
        "has_conflicts": false,
        "detailed_merge_status": null,
        "source_project_id": 12345,
        "web_url": "https://gitlab.com/test/repo/-/merge_requests/1"
    }}]"#,
        head_sha
    );

    repo.setup_mock_glab_with_failing_mr_view(&mr_list_json, Some(12345));

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        assert_cmd_snapshot!("gitlab_mr_view_failure", cmd);
    });
}

/// Test that rate limit errors in `glab ci list` show error status (not NoCI).
///
/// This exercises the failure branch in `detect_gitlab_pipeline`, which is
/// the fallback path when no MR exists for a branch.
#[rstest]
fn test_list_full_with_gitlab_ci_rate_limit(mut repo: TestRepo) {
    setup_gitlab_repo_with_feature(&mut repo);

    // Mock returns empty MR list (no MRs), so we fall through to ci list,
    // which returns a rate limit error
    repo.setup_mock_glab_with_ci_rate_limit(Some(12345));

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        assert_cmd_snapshot!("gitlab_ci_rate_limit", cmd);
    });
}

/// A branch pipeline with no MR renders the bare `#` colored by pipeline
/// status, hyperlinked to the pipeline page (the success path of
/// `detect_gitlab_pipeline`; the rate-limit test above covers its error path).
#[rstest]
fn test_list_full_with_gitlab_pipeline(mut repo: TestRepo) {
    let head_sha = setup_gitlab_repo_with_feature(&mut repo);

    let pipeline_json = format!(
        r#"[{{
        "status": "success",
        "sha": "{head_sha}",
        "web_url": "https://gitlab.com/test-group/test-project/-/pipelines/123"
    }}]"#
    );
    repo.setup_mock_glab_with_pipeline(&pipeline_json, Some(12345));

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        assert_cmd_snapshot!("gitlab_pipeline_success", cmd);
    });
}

/// An expired CI cache entry is refetched, not served: a stale "failed"
/// entry past its 30-60s TTL must not mask the fresh status.
#[rstest]
fn test_ci_cache_expired_entry_refetches(mut repo: TestRepo) {
    use crate::common::TEST_EPOCH;

    let head_sha = setup_github_repo_with_feature(&mut repo);

    // Fresh fetch reports passed
    let pr_json = format!(
        r#"[{{
        "number": 1,
        "headRefOid": "{head_sha}",
        "mergeStateStatus": "CLEAN",
        "statusCheckRollup": [{{"status": "COMPLETED", "conclusion": "SUCCESS"}}],
        "url": "https://github.com/test-owner/test-repo/pull/1",
        "headRepositoryOwner": {{"login": "test-owner"}}
    }}]"#
    );
    repo.setup_mock_gh_with_ci_data(&pr_json);

    // Expired cache entry claiming the CI failed
    let git_dir = repo.git_output(&["rev-parse", "--git-common-dir"]);
    let git_path = if Path::new(&git_dir).is_absolute() {
        std::path::PathBuf::from(&git_dir)
    } else {
        repo.root_path().join(&git_dir)
    };
    let cache_dir = git_path.join("wt").join("cache").join("ci-status");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let expired_at = TEST_EPOCH - 3600;
    std::fs::write(
        cache_dir.join("feature.json"),
        format!(
            r##"{{"status":{{"ci_status":"failed","source":"pr","is_stale":false,"number":{{"number":1,"sigil":"#"}}}},"checked_at":{expired_at},"head":"{head_sha}","branch":"feature"}}"##
        ),
    )
    .unwrap();

    let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
    repo.configure_mock_commands(&mut cmd);
    // Debug logging evaluates the cache-expiry diagnostics' format args
    cmd.env("RUST_LOG", "worktrunk=debug");
    cmd.env("CLICOLOR_FORCE", "1");
    let output = cmd.output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    // Fresh fetch wins: green #1, and the stale red #1 is gone
    assert!(
        stdout.contains("\x1b[32m#1"),
        "expired entry should refetch as green #1:\n{stdout}"
    );
    assert!(
        !stdout.contains("\x1b[31m#1"),
        "stale failed entry must not be served:\n{stdout}"
    );
}

// =============================================================================
// Azure DevOps CI status tests
// =============================================================================

/// Set up a repo with an Azure DevOps remote and a `feature` worktree.
/// Returns the `feature` branch HEAD SHA.
fn setup_azure_repo_with_feature(repo: &mut TestRepo) -> String {
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://dev.azure.com/myorg/myproject/_git/test-repo",
    ]);
    repo.add_worktree("feature");
    setup_tracking_for_all_branches(repo, "origin");
    branch_sha(repo, "feature")
}

/// Run an Azure DevOps CI status test with the given `az repos pr list` and
/// `az pipelines runs list` mock responses.
fn run_azure_ci_status_test(
    repo: &mut TestRepo,
    snapshot_name: &str,
    pr_list_json: &str,
    runs_json: &str,
) {
    repo.setup_mock_az_with_ci_data(pr_list_json, runs_json);

    let settings = setup_snapshot_settings(repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        assert_cmd_snapshot!(snapshot_name, cmd);
    });
}

/// An active PR with `mergeStatus: "conflicts"` surfaces as a Conflicts
/// indicator (exercises `detect_azure_pr`).
#[rstest]
fn test_list_full_with_azure_pr_conflicts(mut repo: TestRepo) {
    let head_sha = setup_azure_repo_with_feature(&mut repo);

    let pr_list_json = format!(
        r#"[{{
        "pullRequestId": 7,
        "mergeStatus": "conflicts",
        "lastMergeSourceCommit": {{"commitId": "{}"}},
        "repository": {{"name": "test-repo", "project": {{"name": "myproject"}}}}
    }}]"#,
        head_sha
    );

    run_azure_ci_status_test(&mut repo, "azure_pr_conflicts", &pr_list_json, "[]");
}

/// An active PR with `mergeStatus: "queued"` surfaces as a Running indicator.
#[rstest]
fn test_list_full_with_azure_pr_queued(mut repo: TestRepo) {
    let head_sha = setup_azure_repo_with_feature(&mut repo);

    let pr_list_json = format!(
        r#"[{{
        "pullRequestId": 7,
        "mergeStatus": "queued",
        "lastMergeSourceCommit": {{"commitId": "{}"}},
        "repository": {{"name": "test-repo", "project": {{"name": "myproject"}}}}
    }}]"#,
        head_sha
    );

    run_azure_ci_status_test(&mut repo, "azure_pr_queued", &pr_list_json, "[]");
}

/// No PR for the branch falls back to the latest pipeline run
/// (exercises `detect_azure_pipeline` via `parse_azure_pipeline_status`).
#[rstest]
fn test_list_full_with_azure_passed_pipeline(mut repo: TestRepo) {
    let head_sha = setup_azure_repo_with_feature(&mut repo);

    let runs_json = format!(
        r#"[{{
        "id": 4242,
        "status": "completed",
        "result": "succeeded",
        "sourceVersion": "{}",
        "repository": {{"id": "1111", "type": "TfsGit", "name": "test-repo"}}
    }}]"#,
        head_sha
    );

    run_azure_ci_status_test(&mut repo, "azure_pipeline_passed", "[]", &runs_json);
}

/// `az pipelines runs list` has no repository filter, so a project's runs on a
/// same-named branch arrive from every repository in it. A newer run from a
/// sibling repository must not stand in for this repository's own run.
#[rstest]
fn test_list_full_azure_pipeline_skips_sibling_repository(mut repo: TestRepo) {
    let head_sha = setup_azure_repo_with_feature(&mut repo);

    let runs_json = format!(
        r#"[{{
        "id": 5000,
        "status": "completed",
        "result": "failed",
        "sourceVersion": "0000000000000000000000000000000000000000",
        "repository": {{"id": "2222", "type": "TfsGit", "name": "other-repo"}}
    }}, {{
        "id": 4242,
        "status": "completed",
        "result": "succeeded",
        "sourceVersion": "{}",
        "repository": {{"id": "1111", "type": "TfsGit", "name": "test-repo"}}
    }}]"#,
        head_sha
    );

    run_azure_ci_status_test(
        &mut repo,
        "azure_pipeline_skips_sibling_repository",
        "[]",
        &runs_json,
    );
}

/// A pipeline run from a different SHA than local HEAD is marked stale (dimmed).
#[rstest]
fn test_list_full_with_azure_stale_pipeline(mut repo: TestRepo) {
    setup_azure_repo_with_feature(&mut repo);

    let runs_json = r#"[{
        "id": 4242,
        "status": "completed",
        "result": "succeeded",
        "sourceVersion": "0000000000000000000000000000000000000000",
        "repository": {"id": "1111", "type": "TfsGit", "name": "test-repo"}
    }]"#;

    run_azure_ci_status_test(&mut repo, "azure_stale_pipeline", "[]", runs_json);
}

/// `az repos pr list` searches every repository in the project unless it is
/// told which one, and `az` infers the repository from the git remote only when
/// `--org` is absent. Since the lookup passes `--org`, it must pass
/// `--repository` too, or a same-named branch's PR in a sibling repository
/// shows up on this repository's row.
#[rstest]
fn test_list_full_azure_pr_lookup_names_the_repository(mut repo: TestRepo) {
    setup_azure_repo_with_feature(&mut repo);
    repo.setup_mock_az_with_ci_data("[]", "[]");

    // Outside the repo under test, so the log can't dirty the working tree the
    // command is inspecting.
    let call_log = worktrunk::testing::tempdir().unwrap();
    let mut cmd = repo.wt_command();
    cmd.args(["list", "--full"]);
    repo.configure_mock_commands(&mut cmd);
    cmd.env("WORKTRUNK_TEST_MOCK_CALL_LOG_DIR", call_log.path());
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "wt list --full should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let calls = mock_calls(call_log.path(), "az");
    let pr_lists: Vec<_> = calls
        .iter()
        .filter(|call| call.starts_with("repos pr list"))
        .collect();
    assert!(
        !pr_lists.is_empty(),
        "the fixture must reach PR detection. calls: {calls:#?}"
    );
    for call in pr_lists {
        assert!(
            call.contains("--repository test-repo"),
            "PR lookup must be scoped to this repository: {call}"
        );
    }
}

/// No PR and no pipeline runs → no CI indicator.
#[rstest]
fn test_list_full_with_azure_no_ci(mut repo: TestRepo) {
    setup_azure_repo_with_feature(&mut repo);
    run_azure_ci_status_test(&mut repo, "azure_no_ci", "[]", "[]");
}

/// A failed `az repos pr list` (e.g., HTTP 429) surfaces as an error indicator
/// rather than NoCI (exercises the failure branch in `detect_azure_pr`).
#[rstest]
fn test_list_full_with_azure_pr_list_error(mut repo: TestRepo) {
    setup_azure_repo_with_feature(&mut repo);
    repo.setup_mock_az_with_detection_errors(
        Some("ERROR: HTTP error 429: Too Many Requests"),
        None,
    );

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        assert_cmd_snapshot!("azure_pr_list_error", cmd);
    });
}

/// A failed `az pipelines runs list` surfaces as an error indicator (exercises
/// the failure branch in `detect_azure_pipeline`, reached when no PR exists
/// for the branch).
#[rstest]
fn test_list_full_with_azure_pipeline_error(mut repo: TestRepo) {
    setup_azure_repo_with_feature(&mut repo);
    repo.setup_mock_az_with_detection_errors(
        None,
        Some("ERROR: HTTP error 429: Too Many Requests"),
    );

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        assert_cmd_snapshot!("azure_pipeline_error", cmd);
    });
}

// =============================================================================
// Gitea CI status tests
// =============================================================================

/// Set up a repo with a Gitea remote and a `feature` worktree carrying its own
/// commit (so its HEAD SHA differs from `main`'s, keeping the per-branch
/// commit-status lookups distinct). Returns the `feature` HEAD SHA.
fn setup_gitea_repo_with_feature(repo: &mut TestRepo) -> String {
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://gitea.example.com/owner/test-repo.git",
    ]);
    let feature_wt = repo.add_worktree("feature");
    repo.commit_in_worktree(
        &feature_wt,
        "gitea-ci.txt",
        "gitea ci test",
        "feat: gitea feature",
    );
    setup_tracking_for_all_branches(repo, "origin");
    branch_sha(repo, "feature")
}

/// Every local branch, each of which is a same-repo branch in the Gitea fixtures
/// and so sends its own `head=<branch>` filter.
fn local_branch_names(repo: &TestRepo) -> Vec<String> {
    repo.git_output(&["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Run a Gitea CI status test with the given `tea api .../pulls` and
/// `tea api .../commits/{sha}/status` mock responses, each an
/// `(HTTP status, body)` pair.
fn run_gitea_ci_status_test(
    repo: &mut TestRepo,
    snapshot_name: &str,
    head_sha: &str,
    pulls: (&str, &str),
    status: (&str, &str),
) {
    repo.setup_mock_tea_with_ci_data(
        "owner",
        "test-repo",
        head_sha,
        &local_branch_names(repo)
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        pulls,
        status,
    );

    let settings = setup_snapshot_settings(repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        assert_cmd_snapshot!(snapshot_name, cmd);
    });
}

/// Gitea's `APIError` body, which the API returns in place of the resource
/// whenever a request fails — and which `tea api` copies to stdout with exit 0,
/// since it never reads the HTTP status.
const GITEA_API_ERROR_BODY: &str = r#"{
    "message": "pq: dial tcp 10.0.0.5:5432: connect: connection refused",
    "url": "https://gitea.example.com/api/swagger"
}"#;

/// The same body a production Gitea sends a non-admin token for that 500:
/// `APIError` with the message blanked. Nothing in it says "error", which is
/// why the status line rather than the body is what the backend reads.
const GITEA_BLANK_ERROR_BODY: &str = r#"{
    "message": "",
    "url": "https://gitea.example.com/api/swagger"
}"#;

/// Build a one-PR `tea api .../pulls` response for the `feature` branch.
fn gitea_feature_pr_json(head_sha: &str, mergeable: bool) -> String {
    format!(
        r#"[{{
        "number": 7,
        "mergeable": {mergeable},
        "html_url": "https://gitea.example.com/owner/test-repo/pulls/7",
        "head": {{
            "ref": "feature",
            "sha": "{head_sha}",
            "repo": {{"owner": {{"login": "owner"}}}}
        }}
    }}]"#
    )
}

/// An open PR with `mergeable: false` surfaces as a Conflicts indicator
/// (exercises `detect_gitea_pr`).
#[rstest]
fn test_list_full_with_gitea_pr_conflicts(mut repo: TestRepo) {
    let head_sha = setup_gitea_repo_with_feature(&mut repo);
    run_gitea_ci_status_test(
        &mut repo,
        "gitea_pr_conflicts",
        &head_sha,
        ("200 OK", &gitea_feature_pr_json(&head_sha, false)),
        ("200 OK", r#"{"state":"","total_count":0}"#),
    );
}

/// No PR for the branch falls back to the HEAD commit's combined status
/// (exercises `detect_gitea_commit_status` and the `failure` state mapping).
#[rstest]
fn test_list_full_with_gitea_commit_status(mut repo: TestRepo) {
    let head_sha = setup_gitea_repo_with_feature(&mut repo);
    run_gitea_ci_status_test(
        &mut repo,
        "gitea_commit_status",
        &head_sha,
        ("200 OK", "[]"),
        ("200 OK", r#"{"state":"failure","total_count":1}"#),
    );
}

/// No PR and no commit statuses → no CI indicator.
#[rstest]
fn test_list_full_with_gitea_no_ci(mut repo: TestRepo) {
    let head_sha = setup_gitea_repo_with_feature(&mut repo);
    run_gitea_ci_status_test(
        &mut repo,
        "gitea_no_ci",
        &head_sha,
        ("200 OK", "[]"),
        ("200 OK", r#"{"state":"","total_count":0}"#),
    );
}

/// A Gitea 500 surfaces as an error indicator rather than NoCI. `tea api` exits 0 here — it copies the
/// response body through whatever the status — so the status line `--include`
/// puts on stderr is what separates this from a PR list.
#[rstest]
fn test_list_full_with_gitea_pr_error_body(mut repo: TestRepo) {
    let head_sha = setup_gitea_repo_with_feature(&mut repo);
    run_gitea_ci_status_test(
        &mut repo,
        "gitea_pr_error_body",
        &head_sha,
        ("500 Internal Server Error", GITEA_API_ERROR_BODY),
        ("200 OK", r#"{"state":"","total_count":0}"#),
    );
}

/// The same `APIError` body from the commit-status lookup (when no PR exists
/// for the branch). Read as data this one is the quieter bug: every field of
/// `GiteaCombinedStatus` defaults, so the error body would deserialize as "no
/// statuses" and paint a blank cell.
#[rstest]
fn test_list_full_with_gitea_commit_status_error_body(mut repo: TestRepo) {
    let head_sha = setup_gitea_repo_with_feature(&mut repo);
    run_gitea_ci_status_test(
        &mut repo,
        "gitea_commit_status_error_body",
        &head_sha,
        ("200 OK", "[]"),
        ("500 Internal Server Error", GITEA_API_ERROR_BODY),
    );
}

/// A 4xx is a failure like a 5xx: whatever the status, a failed call shows the
/// error indicator rather than a blank cell.
#[rstest]
fn test_list_full_with_gitea_not_found(mut repo: TestRepo) {
    let head_sha = setup_gitea_repo_with_feature(&mut repo);
    run_gitea_ci_status_test(
        &mut repo,
        "gitea_not_found",
        &head_sha,
        (
            "404 Not Found",
            r#"{"message":"user redirect does not exist [name: owner]"}"#,
        ),
        ("200 OK", r#"{"state":"","total_count":0}"#),
    );
}

/// Run `wt list --full` against the given `tea api .../pulls` response — an
/// `(HTTP status, body)` pair — and return stderr.
///
/// `RUST_LOG=warn` because `parse_json`'s warning is a `tracing` record and the
/// stderr layer is off at the default verbosity; `-v` would turn it on but bury
/// it under a template expansion per worktree.
fn gitea_ci_status_stderr(repo: &mut TestRepo, head_sha: &str, pulls: (&str, &str)) -> String {
    repo.setup_mock_tea_with_ci_data(
        "owner",
        "test-repo",
        head_sha,
        &local_branch_names(repo)
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        pulls,
        ("200 OK", r#"{"state":"","total_count":0}"#),
    );

    let mut cmd = wt_command();
    repo.configure_wt_cmd(&mut cmd);
    cmd.env("RUST_LOG", "warn");
    cmd.args(["list", "--full"]).current_dir(repo.root_path());
    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "wt list --full failed: {stderr}");
    stderr
}

/// "May indicate a Gitea API change" is reserved for a 2xx whose body isn't the
/// resource, which is the only response that is one.
///
/// The status decides, so the two bodies that used to be the hard cases are
/// now read by what accompanied them. A 500 whose message Gitea blanked says
/// nothing about being an error, and a proxy's HTML page isn't Gitea's shape at
/// all; both reach the PR list as errors on the strength of the status line
/// alone, before any body is parsed.
/// The 200 case is the control: it pins where the warning does belong, and
/// keeps the others from passing merely because nothing logs at all.
///
/// One case per repo, not several runs in one: `wt list` caches CI status per
/// branch for 30s, so a second run against the same HEAD never reaches `tea`.
#[rstest]
#[case::blanked_500_is_an_error(
    ("500 Internal Server Error", GITEA_BLANK_ERROR_BODY),
    false
)]
#[case::proxy_page_is_an_error(("502 Bad Gateway", "<html>Bad Gateway</html>"), false)]
#[case::unknown_200_body_is_a_parse_failure(("200 OK", r#"{"unexpected":1}"#), true)]
fn test_list_full_gitea_parse_warning_is_reserved_for_unknown_bodies(
    mut repo: TestRepo,
    #[case] pulls: (&str, &str),
    #[case] expect_parse_warning: bool,
) {
    let head_sha = setup_gitea_repo_with_feature(&mut repo);
    let stderr = gitea_ci_status_stderr(&mut repo, &head_sha, pulls);

    assert_eq!(
        stderr.contains("Failed to parse tea api pulls JSON"),
        expect_parse_warning,
        "wrong diagnosis for {pulls:?}: {stderr}"
    );
}

/// `tea` itself failing on `tea api .../pulls` surfaces as an error indicator
/// rather than NoCI (exercises the failure branch in `detect_gitea_pr`). A transport failure is the case that does exit non-zero,
/// and `tea` names it on stderr.
#[rstest]
fn test_list_full_with_gitea_tea_failure(mut repo: TestRepo) {
    setup_gitea_repo_with_feature(&mut repo);
    repo.setup_mock_tea_with_detection_error(
        r#"Error: Get "https://gitea.example.com/api/v1/repos/owner/test-repo/pulls": dial tcp 10.0.0.5:443: connect: connection refused"#,
    );

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        assert_cmd_snapshot!("gitea_tea_failure", cmd);
    });
}

/// A failed commit-status lookup (when no PR exists for the branch) surfaces
/// as an error indicator (exercises the failure branch in
/// `fetch_combined_status`, reached via `detect_gitea_commit_status`).
#[rstest]
fn test_list_full_with_gitea_commit_status_tea_failure(mut repo: TestRepo) {
    let head_sha = setup_gitea_repo_with_feature(&mut repo);
    repo.setup_mock_tea_commit_status_error(
        &head_sha,
        r#"Error: Get "https://gitea.example.com/api/v1/repos/owner/test-repo/commits/HEAD/status": dial tcp 10.0.0.5:443: connect: connection refused"#,
    );

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        assert_cmd_snapshot!("gitea_commit_status_tea_failure", cmd);
    });
}

/// `wt list --remotes --full` exercises the commit-status fallback for a
/// remote-only branch and proves it queries the branch's own remote, not the
/// primary one. Two Gitea remotes (`origin` → `owner/test-repo`, `fork` →
/// `forkowner/test-repo`) plus a remote-only `fork/feature-remote` ref. The
/// mock answers only `forkowner/test-repo` SHA-status requests, so a primary-
/// remote lookup in the fallback would return no CI; the green `#` in the
/// snapshot proves the SHA-status path honors `branch.remote`. (The PR path
/// intentionally uses the primary remote, mirroring the `gh` backend; for this
/// branch it returns no PR and we fall through to the SHA-status path.)
#[rstest]
fn test_list_remotes_full_with_gitea_remote_branch(mut repo: TestRepo) {
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://gitea.example.com/owner/test-repo.git",
    ]);
    repo.run_git(&[
        "remote",
        "add",
        "fork",
        "https://gitea.example.com/forkowner/test-repo.git",
    ]);

    // Build the remote-only `fork/feature-remote` ref in a temporary local
    // branch (mirroring how `test_list_with_remotes_and_full` does it for
    // origin), then drop the local copy so the row appears as remote-only.
    repo.run_git(&["checkout", "-b", "feature-remote"]);
    std::fs::write(repo.root_path().join("gitea-fork.txt"), "fork content").unwrap();
    repo.run_git(&["add", "."]);
    repo.run_git(&["commit", "-m", "feat: fork feature"]);
    let head_sha = branch_sha(&repo, "feature-remote");
    repo.run_git(&["update-ref", "refs/remotes/fork/feature-remote", &head_sha]);
    repo.run_git(&["checkout", "main"]);
    repo.run_git(&["branch", "-D", "feature-remote"]);

    repo.setup_mock_tea_with_ci_data(
        "forkowner",
        "test-repo",
        &head_sha,
        &[],
        ("200 OK", "[]"),
        ("200 OK", r#"{"state":"success","total_count":1}"#),
    );

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "list", &["--remotes", "--full"], None);
        repo.configure_mock_commands(&mut cmd);
        assert_cmd_snapshot!("gitea_remote_branch_uses_branch_remote", cmd);
    });
}

/// A PR opened from a fork (head owner ≠ the queried upstream owner) is
/// matched: `wt list --full` lists the *primary* remote's open PRs and filters
/// by the branch's push owner against `head.repo.owner.login`. Two Gitea
/// remotes (`origin` → `upstream/test-repo`, `fork` → `forkowner/test-repo`)
/// and the `feature` branch pushes to `fork`. The mock returns two open PRs for
/// the `feature` ref — a decoy from `other-owner` that must be filtered out and
/// the real one from `forkowner` — and answers the upstream's commit-status
/// lookup with `success`. The green `#7` proves the fork PR matched; a revert to
/// querying/filtering by the branch's own remote would query `forkowner`'s
/// (unmocked) `/pulls` and lose the indicator. Mirrors the GitHub backend's
/// `test_list_full_filters_by_repo_owner`.
#[rstest]
fn test_list_full_with_gitea_fork_pr(mut repo: TestRepo) {
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://gitea.example.com/upstream/test-repo.git",
    ]);
    repo.run_git(&[
        "remote",
        "add",
        "fork",
        "https://gitea.example.com/forkowner/test-repo.git",
    ]);
    let feature_wt = repo.add_worktree("feature");
    repo.commit_in_worktree(
        &feature_wt,
        "gitea-fork-ci.txt",
        "gitea fork ci test",
        "feat: gitea fork feature",
    );
    setup_tracking_for_all_branches(&repo, "fork");
    let head_sha = branch_sha(&repo, "feature");

    let pulls_json = format!(
        r#"[
        {{
            "number": 98,
            "mergeable": true,
            "html_url": "https://gitea.example.com/upstream/test-repo/pulls/98",
            "head": {{"ref": "feature", "sha": "wrong_sha", "repo": {{"owner": {{"login": "other-owner"}}}}}}
        }},
        {{
            "number": 7,
            "mergeable": true,
            "html_url": "https://gitea.example.com/upstream/test-repo/pulls/7",
            "head": {{"ref": "feature", "sha": "{head_sha}", "repo": {{"owner": {{"login": "forkowner"}}}}}}
        }}
    ]"#
    );

    repo.setup_mock_tea_with_ci_data(
        "upstream",
        "test-repo",
        &head_sha,
        &[],
        ("200 OK", &pulls_json),
        ("200 OK", r#"{"state":"success","total_count":1}"#),
    );

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "list", &["--full"], None);
        repo.configure_mock_commands(&mut cmd);
        assert_cmd_snapshot!("gitea_fork_pr", cmd);
    });
}
