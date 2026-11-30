//! `wt config plugins antigravity hook`, the command behind every hook in
//! `plugins/worktrunk/hooks.json`.
use crate::common::{TestRepo, repo};
use rstest::rstest;
use std::io::Write as _;
use std::path::Path;
use std::process::{Output, Stdio};

fn run_hook(repo: &TestRepo, process_cwd: &Path, payload: &str) -> Output {
    let mut cmd = repo.wt_command();
    cmd.args(["config", "plugins", "antigravity", "hook"])
        .current_dir(process_cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn marker(repo: &TestRepo, dir: &Path) -> String {
    let output = repo
        .wt_command()
        .args(["config", "state", "marker", "get"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn stdout_json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "hook stdout was not valid JSON ({e}): {:?}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// Antigravity runs plugin hooks with `<plugin-root>` as the process cwd and
/// sends the agent's `cwd` (and `workspacePaths`) in camelCase JSON on stdin.
/// Markers land on the stdin `cwd` worktree — never the process cwd — and each
/// event writes the JSON response Antigravity expects.
#[rstest]
fn test_antigravity_hook_lifecycle_markers(mut repo: TestRepo) {
    let feature = repo.add_worktree("feature");
    let root = repo.root_path().to_path_buf();
    let plugin_dir = repo.home_path().to_path_buf();

    let pre_invocation = run_hook(
        &repo,
        &plugin_dir,
        &serde_json::json!({
            "hookEventName": "PreInvocation",
            "cwd": feature,
            "workspacePaths": [root],
        })
        .to_string(),
    );
    assert!(pre_invocation.status.success(), "{pre_invocation:?}");
    assert!(pre_invocation.stderr.is_empty(), "{pre_invocation:?}");
    assert_eq!(stdout_json(&pre_invocation), serde_json::json!({}));
    assert_eq!(marker(&repo, &feature), "🤖");
    assert_eq!(marker(&repo, &root), "");

    let ask = run_hook(
        &repo,
        &plugin_dir,
        &serde_json::json!({
            "hookEventName": "PreToolUse",
            "toolCall": { "name": "ask_question", "args": {} },
            "cwd": feature,
        })
        .to_string(),
    );
    assert!(ask.status.success(), "{ask:?}");
    assert_eq!(
        stdout_json(&ask),
        serde_json::json!({ "decision": "allow" })
    );
    assert_eq!(marker(&repo, &feature), "💬");

    // Resume working on next invocation, then fall back to workspacePaths when
    // cwd is absent (as in SessionStart payloads).
    let session_start = run_hook(
        &repo,
        &plugin_dir,
        &serde_json::json!({
            "hookEventName": "SessionStart",
            "workspacePaths": [feature],
        })
        .to_string(),
    );
    assert!(session_start.status.success(), "{session_start:?}");
    assert_eq!(stdout_json(&session_start), serde_json::json!({}));
    assert_eq!(marker(&repo, &feature), "🤖");

    // PostToolUse and PostInvocation leave the marker alone and return `{}`.
    for event in ["PostToolUse", "PostInvocation"] {
        let noop = run_hook(
            &repo,
            &plugin_dir,
            &serde_json::json!({
                "hookEventName": event,
                "cwd": feature,
            })
            .to_string(),
        );
        assert!(noop.status.success(), "{noop:?}");
        assert_eq!(stdout_json(&noop), serde_json::json!({}));
        assert_eq!(marker(&repo, &feature), "🤖");
    }

    let stop = run_hook(
        &repo,
        &plugin_dir,
        &serde_json::json!({
            "hookEventName": "Stop",
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true,
            "cwd": feature,
        })
        .to_string(),
    );
    assert!(stop.status.success(), "{stop:?}");
    assert!(stop.stderr.is_empty(), "{stop:?}");
    assert_eq!(stdout_json(&stop), serde_json::json!({}));
    assert_eq!(marker(&repo, &feature), "💬");

    // Non-repo cwd falls back to workspacePaths rather than stopping early
    // (transitioning 💬 → 🤖 proves the fallback ran rather than no-oping).
    let non_repo_cwd = run_hook(
        &repo,
        &plugin_dir,
        &serde_json::json!({
            "hookEventName": "PreInvocation",
            "cwd": plugin_dir,
            "workspacePaths": [plugin_dir, feature],
        })
        .to_string(),
    );
    assert!(non_repo_cwd.status.success(), "{non_repo_cwd:?}");
    assert_eq!(stdout_json(&non_repo_cwd), serde_json::json!({}));
    assert_eq!(marker(&repo, &feature), "🤖");
}

/// Without `cwd` or `workspacePaths`, the hook must not fall back to the
/// process cwd (which is the plugin directory at runtime), and a non-repo
/// target directory must still exit 0 with `{}`.
#[rstest]
fn test_antigravity_hook_missing_or_non_repo_target(repo: TestRepo) {
    let root = repo.root_path();

    // Even when the hook process happens to sit inside a repo, missing payload
    // paths leave that repo unmarked.
    let no_paths = run_hook(&repo, root, r#"{"hookEventName":"PreInvocation"}"#);
    assert!(no_paths.status.success(), "{no_paths:?}");
    assert_eq!(stdout_json(&no_paths), serde_json::json!({}));
    assert_eq!(marker(&repo, root), "");

    let missing = repo.home_path().join("missing");
    let non_repo = run_hook(
        &repo,
        root,
        &serde_json::json!({
            "hookEventName": "Stop",
            "cwd": missing,
        })
        .to_string(),
    );
    assert!(non_repo.status.success(), "{non_repo:?}");
    assert_eq!(stdout_json(&non_repo), serde_json::json!({}));
    assert_eq!(marker(&repo, root), "");

    let invalid = run_hook(&repo, root, "not json");
    assert!(!invalid.status.success());
}

/// Runs the literal commands from `plugins/worktrunk/hooks.json` with
/// `plugins/worktrunk` as cwd, verifying both the live `wt` path and the
/// missing-`wt` fallback (`|| echo ...`) produce valid Antigravity JSON.
#[cfg(unix)]
#[rstest]
fn test_antigravity_hooks_json_commands_end_to_end(repo: TestRepo) {
    use std::process::Command;

    let plugin_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/worktrunk");
    let hooks: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(plugin_root.join("hooks.json")).unwrap())
            .unwrap();
    let group = &hooks["worktrunk"];
    let cases = [
        (
            "PreInvocation",
            group["PreInvocation"][0]["command"].as_str().unwrap(),
            serde_json::json!({}),
            "🤖",
        ),
        (
            "PreToolUse",
            group["PreToolUse"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap(),
            serde_json::json!({ "decision": "allow" }),
            "💬",
        ),
        (
            "Stop",
            group["Stop"][0]["command"].as_str().unwrap(),
            serde_json::json!({}),
            "💬",
        ),
    ];

    let wt_bin = worktrunk::testing::wt_bin();
    let run_shell_command = |command: &str, bin: &Path, payload: &str| -> Output {
        let mut cmd = Command::new("sh");
        repo.configure_wt_cmd(&mut cmd);
        let mut child = cmd
            .args(["-c", command])
            .current_dir(&plugin_root)
            .env("WORKTRUNK_BIN", bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The fallback case's `wt.sh` exits before reading stdin, so the
        // child can close the pipe before this write lands. Exit status and
        // stdout are asserted below either way.
        match child.stdin.take().unwrap().write_all(payload.as_bytes()) {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
            result => result.unwrap(),
        }
        child.wait_with_output().unwrap()
    };

    for (event, command, expected_json, expected_marker) in cases {
        let payload = serde_json::json!({
            "hookEventName": event,
            "cwd": repo.root_path(),
        })
        .to_string();

        let live = run_shell_command(command, &wt_bin, &payload);
        assert!(live.status.success(), "{event} live failed: {live:?}");
        assert_eq!(stdout_json(&live), expected_json, "{event} live stdout");
        assert_eq!(marker(&repo, repo.root_path()), expected_marker);

        let fallback = run_shell_command(command, Path::new("/nonexistent/wt"), &payload);
        assert!(
            fallback.status.success(),
            "{event} fallback failed: {fallback:?}"
        );
        assert_eq!(
            stdout_json(&fallback),
            expected_json,
            "{event} fallback stdout"
        );
    }
}
