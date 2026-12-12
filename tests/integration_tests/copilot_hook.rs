//! Tests for `wt config plugins copilot` and `dev/copilot-hooks.json`.

use std::fs;
use std::path::Path;

use rstest::rstest;
use tempfile::TempDir;

use crate::common::{
    TestRepo, repo, set_temp_home_env, set_xdg_config_path, temp_home, wt_command,
};

#[rstest]
fn test_copilot_install_writes_and_updates_hooks(temp_home: TempDir) {
    let mut cmd = wt_command();
    set_temp_home_env(&mut cmd, temp_home.path());
    cmd.args(["config", "plugins", "copilot", "install", "--yes"]);

    let output = cmd.output().expect("install command should run");
    assert!(output.status.success(), "install failed: {output:?}");

    let hooks_path = temp_home.path().join(".copilot/hooks/worktrunk.json");
    assert!(hooks_path.exists(), "hooks file should exist after install");

    let content = fs::read_to_string(&hooks_path).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&content).expect("valid JSON");
    assert_eq!(parsed["version"], 1);
    assert!(
        parsed["hooks"].get("sessionStart").is_none(),
        "sessionStart should not set working marker before prompt"
    );
    assert_eq!(
        parsed["hooks"]["notification"][0]["matcher"],
        "permission_prompt|elicitation_dialog"
    );
    for event in [
        "userPromptSubmitted",
        "notification",
        "agentStop",
        "sessionEnd",
    ] {
        let entry = &parsed["hooks"][event][0];
        assert_eq!(entry["type"], "command", "missing command type for {event}");
        assert!(
            entry["bash"].as_str().is_some_and(|s| !s.is_empty()),
            "missing bash command for {event}"
        );
        assert!(
            entry["powershell"].as_str().is_some_and(|s| !s.is_empty()),
            "missing powershell command for {event}"
        );
    }

    // Re-running install is an idempotent no-op.
    let mut cmd = wt_command();
    set_temp_home_env(&mut cmd, temp_home.path());
    cmd.args(["config", "plugins", "copilot", "install", "--yes"]);
    let again = cmd.output().expect("second install should run");
    assert!(again.status.success(), "second install failed: {again:?}");
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(
        stderr.contains("Plugin already installed"),
        "expected already installed message: {stderr}"
    );

    // Outdated content is replaced on install --yes.
    fs::write(&hooks_path, "{\"version\":1,\"hooks\":{}}\n").unwrap();
    let mut cmd = wt_command();
    set_temp_home_env(&mut cmd, temp_home.path());
    cmd.args(["config", "plugins", "copilot", "install", "--yes"]);
    let update = cmd.output().expect("update install should run");
    assert!(update.status.success(), "update install failed: {update:?}");
    assert_eq!(fs::read_to_string(&hooks_path).unwrap(), content);
}

#[rstest]
fn test_copilot_install_honors_copilot_home_and_empty_override(temp_home: TempDir) {
    let custom_home = temp_home.path().join("custom-copilot");
    let mut cmd = wt_command();
    set_temp_home_env(&mut cmd, temp_home.path());
    cmd.env("COPILOT_HOME", &custom_home);
    cmd.args(["config", "plugins", "copilot", "install", "--yes"]);
    let output = cmd.output().expect("install should run");
    assert!(output.status.success(), "install failed: {output:?}");
    assert!(custom_home.join("hooks/worktrunk.json").exists());
    assert!(
        !temp_home
            .path()
            .join(".copilot/hooks/worktrunk.json")
            .exists()
    );

    // Leading tilde expands against home directory.
    let cwd = worktrunk::testing::tempdir().unwrap();
    let mut cmd = wt_command();
    set_temp_home_env(&mut cmd, temp_home.path());
    cmd.current_dir(cwd.path());
    cmd.env("COPILOT_HOME", "~/tilde-copilot");
    cmd.args(["config", "plugins", "copilot", "install", "--yes"]);
    let output = cmd.output().expect("tilde install should run");
    assert!(output.status.success(), "tilde install failed: {output:?}");
    assert!(
        temp_home
            .path()
            .join("tilde-copilot/hooks/worktrunk.json")
            .exists()
    );
    assert!(!cwd.path().join("~").exists());

    // Exported-but-empty COPILOT_HOME behaves as unset.
    let mut cmd = wt_command();
    set_temp_home_env(&mut cmd, temp_home.path());
    cmd.current_dir(cwd.path());
    cmd.env("COPILOT_HOME", "");
    cmd.args(["config", "plugins", "copilot", "install", "--yes"]);
    let output = cmd.output().expect("empty override install should run");
    assert!(
        output.status.success(),
        "empty override install failed: {output:?}"
    );
    assert!(
        temp_home
            .path()
            .join(".copilot/hooks/worktrunk.json")
            .exists()
    );
    assert!(!cwd.path().join("hooks").exists());
}

#[rstest]
fn test_copilot_prompt_declined_and_uninstall(temp_home: TempDir) {
    // Non-TTY prompt declines install without --yes.
    let mut cmd = wt_command();
    set_temp_home_env(&mut cmd, temp_home.path());
    cmd.args(["config", "plugins", "copilot", "install"]);
    let declined = cmd.output().expect("declined install should run");
    assert!(declined.status.success(), "{declined:?}");
    let hooks_path = temp_home.path().join(".copilot/hooks/worktrunk.json");
    assert!(!hooks_path.exists());

    // Uninstall on absent file is a clean no-op.
    let mut cmd = wt_command();
    set_temp_home_env(&mut cmd, temp_home.path());
    cmd.args(["config", "plugins", "copilot", "uninstall", "--yes"]);
    let missing = cmd.output().expect("missing uninstall should run");
    assert!(missing.status.success(), "{missing:?}");

    // Install, decline uninstall, then uninstall --yes.
    let mut cmd = wt_command();
    set_temp_home_env(&mut cmd, temp_home.path());
    cmd.args(["config", "plugins", "copilot", "install", "--yes"]);
    assert!(cmd.output().unwrap().status.success());
    assert!(hooks_path.exists());

    let mut cmd = wt_command();
    set_temp_home_env(&mut cmd, temp_home.path());
    cmd.args(["config", "plugins", "copilot", "uninstall"]);
    let decline_remove = cmd.output().expect("declined uninstall should run");
    assert!(decline_remove.status.success(), "{decline_remove:?}");
    assert!(hooks_path.exists());

    let mut cmd = wt_command();
    set_temp_home_env(&mut cmd, temp_home.path());
    cmd.args(["config", "plugins", "copilot", "uninstall", "--yes"]);
    let remove = cmd.output().expect("uninstall should run");
    assert!(remove.status.success(), "{remove:?}");
    assert!(!hooks_path.exists());
}

#[rstest]
#[case(None, "Plugin not installed")]
#[case(Some("{\"version\":1,\"hooks\":{}}\n"), "Plugin outdated")]
#[case(Some("CURRENT"), "Plugin installed")]
fn test_config_show_copilot_hooks_status(
    mut repo: TestRepo,
    temp_home: TempDir,
    #[case] plugin_content: Option<&str>,
    #[case] expected_status: &str,
) {
    repo.setup_mock_ci_tools_unauthenticated();
    let hooks_path = temp_home.path().join(".copilot/hooks/worktrunk.json");
    if let Some(content) = plugin_content {
        fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
        if content == "CURRENT" {
            let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
            let current = fs::read_to_string(repo_root.join("dev/copilot-hooks.json")).unwrap();
            fs::write(&hooks_path, current).unwrap();
        } else {
            fs::write(&hooks_path, content).unwrap();
        }
    }

    let global_config_dir = temp_home.path().join(".config").join("worktrunk");
    fs::create_dir_all(&global_config_dir).unwrap();
    fs::write(global_config_dir.join("config.toml"), "").unwrap();

    let mut cmd = repo.wt_command();
    cmd.args(["config", "show"]).current_dir(repo.root_path());
    set_temp_home_env(&mut cmd, temp_home.path());
    set_xdg_config_path(&mut cmd, temp_home.path());
    cmd.env("WORKTRUNK_TEST_COPILOT_INSTALLED", "1");

    let output = cmd.output().expect("config show should run");
    assert!(output.status.success(), "config show failed: {output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("COPILOT CLI"),
        "missing Copilot CLI section: {stdout}"
    );
    assert!(
        stdout.contains(expected_status),
        "missing Copilot CLI status: {stdout}"
    );
    if expected_status != "Plugin installed" {
        assert!(
            stdout.contains("wt config plugins copilot install"),
            "missing Copilot CLI install hint: {stdout}"
        );
    }
}

#[cfg(feature = "shell-integration-tests")]
fn marker(repo: &TestRepo, dir: &Path) -> String {
    let output = repo
        .wt_command()
        .args(["config", "state", "marker", "get"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

#[cfg(feature = "shell-integration-tests")]
fn link_or_copy_wt(wt_bin: &Path, dest: &Path) {
    if fs::hard_link(wt_bin, dest).is_err() {
        fs::copy(wt_bin, dest).expect("failed to copy wt binary");
    }
}

#[cfg(all(unix, feature = "shell-integration-tests"))]
#[rstest]
fn test_copilot_hooks_json_commands_end_to_end(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::{Command, Output};

    let feature = repo.add_worktree("feature");
    let non_repo = repo.home_path().to_path_buf();
    let hooks_file = Path::new(env!("CARGO_MANIFEST_DIR")).join("dev/copilot-hooks.json");
    let hooks: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&hooks_file).unwrap()).unwrap();

    let wt_bin = worktrunk::testing::wt_bin();
    let run_bash =
        |command: &str, cwd: &Path, bin: Option<&Path>, path_override: Option<&Path>| -> Output {
            let mut cmd = Command::new("/bin/bash");
            repo.configure_wt_cmd(&mut cmd);
            cmd.args(["-c", command]).current_dir(cwd);
            match bin {
                Some(bin) => {
                    cmd.env("WORKTRUNK_BIN", bin);
                }
                None => {
                    cmd.env_remove("WORKTRUNK_BIN");
                }
            }
            if let Some(dir) = path_override {
                cmd.env("PATH", dir);
            }
            cmd.output().unwrap()
        };

    for (event, expected_marker) in [
        ("userPromptSubmitted", "🤖"),
        ("notification", "💬"),
        ("userPromptSubmitted", "🤖"),
        ("agentStop", "💬"),
        ("sessionEnd", ""),
    ] {
        let command = hooks["hooks"][event][0]["bash"].as_str().unwrap();
        let output = run_bash(command, &feature, Some(&wt_bin), None);
        assert!(output.status.success(), "{event} failed: {output:?}");
        assert_eq!(marker(&repo, &feature), expected_marker, "{event} marker");

        // Outside a git repository, the hook exits 0 without touching the repo.
        let outside = run_bash(command, &non_repo, Some(&wt_bin), None);
        assert!(
            outside.status.success(),
            "{event} outside repo failed: {outside:?}"
        );

        // Missing wt binary never fails the hook.
        let empty_bin = worktrunk::testing::tempdir().unwrap();
        let missing = run_bash(command, &feature, None, Some(empty_bin.path()));
        assert!(
            missing.status.success(),
            "{event} missing wt failed: {missing:?}"
        );
    }

    // WindowsApps alias named `wt` must be skipped rather than invoked.
    let fake_bin = worktrunk::testing::tempdir().unwrap();
    let windows_apps = fake_bin.path().join("WindowsApps");
    fs::create_dir_all(&windows_apps).unwrap();
    let fake_wt = windows_apps.join("wt");
    fs::write(
        &fake_wt,
        "#!/bin/sh\n: > \"$WORKTRUNK_TEST_WINDOWSAPPS_SENTINEL\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&fake_wt, fs::Permissions::from_mode(0o755)).unwrap();

    // Prove the stub itself records invocation under the minimal PATH (no external `touch`).
    let probe_sentinel = fake_bin.path().join("probe-sentinel");
    let probe_out = Command::new(&fake_wt)
        .env("PATH", &windows_apps)
        .env("WORKTRUNK_TEST_WINDOWSAPPS_SENTINEL", &probe_sentinel)
        .output()
        .unwrap();
    assert!(
        probe_sentinel.exists(),
        "WindowsApps stub must detect execution under minimal PATH: {probe_out:?}"
    );

    let sentinel = fake_bin.path().join("windowsapps-invoked");
    let prompt_cmd = hooks["hooks"]["userPromptSubmitted"][0]["bash"]
        .as_str()
        .unwrap();
    let mut win_cmd = Command::new("/bin/bash");
    repo.configure_wt_cmd(&mut win_cmd);
    win_cmd
        .args(["-c", prompt_cmd])
        .current_dir(&feature)
        .env_remove("WORKTRUNK_BIN")
        .env("PATH", &windows_apps)
        .env("WORKTRUNK_TEST_WINDOWSAPPS_SENTINEL", &sentinel);
    let win_alias_out = win_cmd.output().unwrap();
    assert!(win_alias_out.status.success(), "{win_alias_out:?}");
    assert!(
        !sentinel.exists(),
        "WindowsApps wt alias should never be executed"
    );
    assert_eq!(marker(&repo, &feature), "");
}

#[cfg(feature = "shell-integration-tests")]
#[rstest]
fn test_copilot_hooks_json_powershell_commands_end_to_end(mut repo: TestRepo) {
    use std::ffi::{OsStr, OsString};
    use std::path::PathBuf;
    use std::process::{Command, Output};

    let pwsh = which::which("pwsh").expect("shell-integration-tests requires pwsh on PATH");

    // Preserve system/git tools while dropping any directory with a preinstalled
    // `wt.exe` or `git-wt.exe` (e.g., ~/.cargo/bin or System WindowsApps).
    let clean_system_path: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths)
                .filter(|dir| !dir.join("wt.exe").exists() && !dir.join("git-wt.exe").exists())
                .collect()
        })
        .unwrap_or_default();
    let join_with_system_path = |extra: &[&Path], system: &[PathBuf]| -> OsString {
        std::env::join_paths(
            extra
                .iter()
                .copied()
                .chain(system.iter().map(PathBuf::as_path)),
        )
        .unwrap()
    };

    let feature = repo.add_worktree("feature");
    let non_repo = repo.home_path().to_path_buf();
    let hooks_file = Path::new(env!("CARGO_MANIFEST_DIR")).join("dev/copilot-hooks.json");
    let hooks: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&hooks_file).unwrap()).unwrap();

    let wt_bin = worktrunk::testing::wt_bin();
    let run_pwsh =
        |command: &str, cwd: &Path, bin: Option<&Path>, path_override: Option<&OsStr>| -> Output {
            let mut cmd = Command::new(&pwsh);
            repo.configure_wt_cmd(&mut cmd);
            cmd.args(["-NoProfile", "-NonInteractive", "-Command", command])
                .current_dir(cwd);
            match bin {
                Some(bin) => {
                    cmd.env("WORKTRUNK_BIN", bin);
                }
                None => {
                    cmd.env_remove("WORKTRUNK_BIN");
                }
            }
            if let Some(path) = path_override {
                cmd.env("PATH", path);
            }
            cmd.output().expect("pwsh command should run")
        };

    // Case 1: All 4 powershell hook commands end-to-end via WORKTRUNK_BIN,
    // outside a git repository, and when no wt binary is available.
    for (event, expected_marker) in [
        ("userPromptSubmitted", "🤖"),
        ("notification", "💬"),
        ("userPromptSubmitted", "🤖"),
        ("agentStop", "💬"),
        ("sessionEnd", ""),
    ] {
        let command = hooks["hooks"][event][0]["powershell"].as_str().unwrap();
        let output = run_pwsh(command, &feature, Some(&wt_bin), None);
        assert!(output.status.success(), "{event} failed: {output:?}");
        assert_eq!(
            marker(&repo, &feature),
            expected_marker,
            "{event} powershell marker"
        );

        let outside = run_pwsh(command, &non_repo, Some(&wt_bin), None);
        assert!(
            outside.status.success(),
            "{event} outside repo failed: {outside:?}"
        );

        let empty_bin = worktrunk::testing::tempdir().unwrap();
        let empty_path = join_with_system_path(&[empty_bin.path()], &clean_system_path);
        let missing = run_pwsh(command, &feature, None, Some(&empty_path));
        assert!(
            missing.status.success(),
            "{event} missing wt failed: {missing:?}"
        );
    }

    let prompt_cmd = hooks["hooks"]["userPromptSubmitted"][0]["powershell"]
        .as_str()
        .unwrap();
    let end_cmd = hooks["hooks"]["sessionEnd"][0]["powershell"]
        .as_str()
        .unwrap();

    // Case 2: `git-wt.exe` discovery on PATH.
    let git_wt_dir = worktrunk::testing::tempdir().unwrap();
    link_or_copy_wt(&wt_bin, &git_wt_dir.path().join("git-wt.exe"));
    let git_wt_path = join_with_system_path(&[git_wt_dir.path()], &clean_system_path);
    let out = run_pwsh(prompt_cmd, &feature, None, Some(&git_wt_path));
    assert!(out.status.success(), "git-wt.exe prompt failed: {out:?}");
    assert_eq!(marker(&repo, &feature), "🤖", "git-wt.exe set marker");
    let out = run_pwsh(end_cmd, &feature, None, Some(&git_wt_path));
    assert!(
        out.status.success(),
        "git-wt.exe sessionEnd failed: {out:?}"
    );
    assert_eq!(marker(&repo, &feature), "", "git-wt.exe cleared marker");

    // Case 3: Only `WindowsApps/wt.exe` on PATH must be skipped.
    let only_winapps_root = worktrunk::testing::tempdir().unwrap();
    let only_winapps = only_winapps_root.path().join("WindowsApps");
    fs::create_dir_all(&only_winapps).unwrap();
    link_or_copy_wt(&wt_bin, &only_winapps.join("wt.exe"));
    let only_winapps_path = join_with_system_path(&[&only_winapps], &clean_system_path);

    let probe = Command::new(&pwsh)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-Command wt.exe -All -ErrorAction SilentlyContinue | Select-Object -First 1).Source",
        ])
        .env("PATH", &only_winapps_path)
        .output()
        .expect("probe pwsh should run");
    let probe_src = String::from_utf8_lossy(&probe.stdout).trim().to_string();
    assert!(
        probe.status.success()
            && probe_src.contains("WindowsApps")
            && probe_src.to_ascii_lowercase().ends_with("wt.exe"),
        "WindowsApps stub must be discoverable by Get-Command wt.exe: stdout={probe_src:?}, stderr={}",
        String::from_utf8_lossy(&probe.stderr)
    );

    let only_out = run_pwsh(prompt_cmd, &feature, None, Some(&only_winapps_path));
    assert!(only_out.status.success(), "{only_out:?}");
    assert_eq!(
        marker(&repo, &feature),
        "",
        "WindowsApps wt.exe must be skipped"
    );

    // Case 4: `WindowsApps/wt.exe` before real `worktrunk/wt.exe` on PATH
    // must skip WindowsApps and fall through to the real binary.
    let precedence_root = worktrunk::testing::tempdir().unwrap();
    let bad_winapps = precedence_root.path().join("WindowsApps");
    let real_wt_dir = precedence_root.path().join("worktrunk");
    fs::create_dir_all(&bad_winapps).unwrap();
    fs::create_dir_all(&real_wt_dir).unwrap();
    let bad_wt = bad_winapps.join("wt.exe");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::write(&bad_wt, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&bad_wt, fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(windows)]
    fs::write(&bad_wt, b"").unwrap();
    link_or_copy_wt(&wt_bin, &real_wt_dir.join("wt.exe"));

    let precedence_path = join_with_system_path(&[&bad_winapps, &real_wt_dir], &clean_system_path);
    let prec_prompt = run_pwsh(prompt_cmd, &feature, None, Some(&precedence_path));
    assert!(
        prec_prompt.status.success(),
        "precedence prompt failed: {prec_prompt:?}"
    );
    assert_eq!(
        marker(&repo, &feature),
        "🤖",
        "real wt.exe after WindowsApps should set marker"
    );
    let prec_end = run_pwsh(end_cmd, &feature, None, Some(&precedence_path));
    assert!(
        prec_end.status.success(),
        "precedence sessionEnd failed: {prec_end:?}"
    );
    assert_eq!(
        marker(&repo, &feature),
        "",
        "real wt.exe after WindowsApps should clear marker"
    );
}
