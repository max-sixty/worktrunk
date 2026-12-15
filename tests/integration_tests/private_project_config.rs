//! The user-config `project-config` key: a templated path whose file, when it
//! exists, replaces the repository's `.config/wt.toml`.

use crate::common::{TestRepo, repo, set_temp_home_env, temp_home, wt_command};
use rstest::rstest;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

/// Run `wt config show --format=json` from `cwd` and return the `project` object.
fn project_section(
    repo: &TestRepo,
    temp_home: &Path,
    cwd: &Path,
    env: &[(&str, &Path)],
) -> serde_json::Value {
    let mut cmd = wt_command();
    repo.configure_wt_cmd(&mut cmd);
    set_temp_home_env(&mut cmd, temp_home);
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.args(["config", "show", "--format=json"])
        .current_dir(cwd);
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["project"].clone()
}

fn set_origin_url(repo: &TestRepo, url: &str) {
    repo.run_git(&["remote", "set-url", "origin", url]);
}

/// When the templated file exists it is the project config, all or nothing:
/// keys only the repository's `.config/wt.toml` sets are not merged in.
#[rstest]
fn test_private_project_config_replaces_repo_config(repo: TestRepo, temp_home: TempDir) {
    set_origin_url(&repo, "https://github.com/acme/widget.git");
    repo.write_project_config("pre-start = \"repo-hook\"\n[list]\nurl = \"http://repo\"\n");
    let private = temp_home.path().join("private/wt/acme/widget.toml");
    fs::create_dir_all(private.parent().unwrap()).unwrap();
    fs::write(&private, "pre-start = \"private-hook\"\n").unwrap();
    repo.write_test_config(
        "project-config = \"~/private/wt/{{ owner }}/{{ remote_repo }}.toml\"\n",
    );

    let project = project_section(&repo, temp_home.path(), repo.root_path(), &[]);
    assert_eq!(project["config"]["pre-start"], "private-hook", "{project}");
    assert!(project["config"]["list"].is_null(), "{project}");
    assert!(
        project["path"].as_str().unwrap().ends_with("widget.toml"),
        "{project}"
    );
}

/// Every worktree of the repository reads the same file, including the
/// `{{ repo_path }}`-anchored form that keeps it inside the clone.
#[rstest]
fn test_private_project_config_shared_by_linked_worktrees(mut repo: TestRepo, temp_home: TempDir) {
    let feature = repo.add_worktree("feature");
    fs::write(
        repo.root_path().join(".git/wt.toml"),
        "pre-start = \"in-git-dir\"\n",
    )
    .unwrap();
    repo.write_test_config("project-config = \"{{ repo_path }}/.git/wt.toml\"\n");

    for cwd in [repo.root_path(), feature.as_path()] {
        let project = project_section(&repo, temp_home.path(), cwd, &[]);
        assert_eq!(project["config"]["pre-start"], "in-git-dir", "{project}");
    }
}

/// A missing file leaves the repository's own project config in place.
#[rstest]
fn test_private_project_config_missing_file_falls_back(repo: TestRepo, temp_home: TempDir) {
    repo.write_project_config("pre-start = \"repo-hook\"\n");
    repo.write_test_config("project-config = \"~/nowhere/{{ repo }}.toml\"\n");

    let project = project_section(&repo, temp_home.path(), repo.root_path(), &[]);
    assert_eq!(project["config"]["pre-start"], "repo-hook", "{project}");
}

/// Without a parseable remote URL, a template keyed on the remote matches no
/// file rather than failing, so the repository keeps its own config.
#[rstest]
fn test_private_project_config_without_remote_owner(repo: TestRepo, temp_home: TempDir) {
    repo.run_git(&["remote", "remove", "origin"]);
    repo.write_project_config("pre-start = \"repo-hook\"\n");
    repo.write_test_config(
        "project-config = \"~/private/wt/{{ owner }}/{{ remote_repo }}.toml\"\n",
    );

    let project = project_section(&repo, temp_home.path(), repo.root_path(), &[]);
    assert_eq!(project["config"]["pre-start"], "repo-hook", "{project}");
}

/// `WORKTRUNK_PROJECT_CONFIG_PATH` names the source outright, above the
/// user's `project-config`.
#[rstest]
fn test_private_project_config_yields_to_env_override(repo: TestRepo, temp_home: TempDir) {
    let private = temp_home.path().join("private.toml");
    fs::write(&private, "pre-start = \"private-hook\"\n").unwrap();
    repo.write_test_config("project-config = \"~/private.toml\"\n");
    let override_dir = worktrunk::testing::tempdir().unwrap();
    let override_path = override_dir.path().join("override.toml");
    fs::write(&override_path, "pre-start = \"override-hook\"\n").unwrap();

    let project = project_section(
        &repo,
        temp_home.path(),
        repo.root_path(),
        &[("WORKTRUNK_PROJECT_CONFIG_PATH", override_path.as_path())],
    );
    assert_eq!(project["config"]["pre-start"], "override-hook", "{project}");
}

/// Hooks from the private file run, and they pass through the same approval
/// gate as any project hook: without `--yes` and no TTY, nothing runs.
#[rstest]
fn test_private_project_config_hooks_run_after_approval(repo: TestRepo, temp_home: TempDir) {
    repo.write_project_config("pre-merge = \"echo repo > repo-marker\"\n");
    let private = temp_home.path().join("private.toml");
    fs::write(&private, "pre-merge = \"echo private > private-marker\"\n").unwrap();
    repo.write_test_config("project-config = \"~/private.toml\"\n");

    let run = |yes: bool| {
        let mut cmd = wt_command();
        repo.configure_wt_cmd(&mut cmd);
        set_temp_home_env(&mut cmd, temp_home.path());
        cmd.args(["hook", "pre-merge"]);
        if yes {
            cmd.arg("--yes");
        }
        cmd.current_dir(repo.root_path()).output().unwrap()
    };

    let declined = run(false);
    assert!(!declined.status.success());
    assert!(!repo.root_path().join("private-marker").exists());

    let approved = run(true);
    assert!(
        approved.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&approved.stderr)
    );
    assert!(repo.root_path().join("private-marker").exists());
    assert!(!repo.root_path().join("repo-marker").exists());
}

/// A template that can't expand fails loudly, naming the key, rather than
/// silently falling back to the repository's config.
#[rstest]
fn test_private_project_config_bad_template_fails(repo: TestRepo, temp_home: TempDir) {
    repo.write_project_config("pre-merge = \"echo repo > repo-marker\"\n");
    repo.write_test_config("project-config = \"{{ nope }}\"\n");

    let mut cmd = wt_command();
    repo.configure_wt_cmd(&mut cmd);
    set_temp_home_env(&mut cmd, temp_home.path());
    let output = cmd
        .args(["hook", "pre-merge", "--yes"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "stderr: {stderr}");
    assert!(stderr.contains("project-config"), "stderr: {stderr}");
    assert!(!repo.root_path().join("repo-marker").exists());
}
