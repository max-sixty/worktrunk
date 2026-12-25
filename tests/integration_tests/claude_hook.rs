//! `wt config plugins claude hook`, the command behind every hook in the
//! Claude Code plugin's `hooks/hooks.json`.
use crate::common::{TestRepo, activity_marker, output_with_config_lock_held, repo};
use rstest::rstest;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Runs the hook with `payload` on stdin, as Claude Code does from `cwd` for
/// a session launched in `project_dir`.
fn run_hook(repo: &TestRepo, cwd: &Path, project_dir: &Path, payload: &str) -> Output {
    let mut cmd = repo.wt_command();
    cmd.env("CLAUDE_PROJECT_DIR", project_dir);
    spawn_hook(cmd, cwd, payload)
}

/// Runs the hook with no `CLAUDE_PROJECT_DIR`, so it falls back to `cwd`.
fn run_hook_without_project_dir(repo: &TestRepo, cwd: &Path, payload: &str) -> Output {
    let mut cmd = repo.wt_command();
    cmd.env_remove("CLAUDE_PROJECT_DIR");
    spawn_hook(cmd, cwd, payload)
}

fn spawn_hook(mut cmd: Command, cwd: &Path, payload: &str) -> Output {
    cmd.args(["config", "plugins", "claude", "hook"])
        .current_dir(cwd)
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

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Markers land on the session's launch worktree even after a shell `cd`
/// moves the hook's cwd elsewhere (#3921).
#[rstest]
fn test_claude_hook_markers_follow_project_dir(mut repo: TestRepo) {
    let feature = repo.add_worktree("feature");
    let root = repo.root_path().to_path_buf();

    let prompt = run_hook(
        &repo,
        &feature,
        &root,
        r#"{"hook_event_name":"UserPromptSubmit","prompt":"hi"}"#,
    );
    assert!(prompt.status.success());
    assert_eq!(activity_marker(&repo, &root), "🤖");
    assert_eq!(activity_marker(&repo, &feature), "");

    let stop = run_hook(&repo, &feature, &root, r#"{"hook_event_name":"Stop"}"#);
    assert!(stop.status.success());
    assert!(
        stop.stderr.is_empty(),
        "marker hook wrote to stderr: {stop:?}"
    );
    assert_eq!(activity_marker(&repo, &root), "💬");

    let end = run_hook(
        &repo,
        &feature,
        &root,
        r#"{"hook_event_name":"SessionEnd","reason":"exit"}"#,
    );
    assert!(end.status.success());
    assert_eq!(activity_marker(&repo, &root), "");
}

/// A turn that ends without `Stop` — on an API error (`StopFailure`) or an
/// interrupt (`Interrupt`) — still leaves the session waiting on the user.
#[rstest]
fn test_claude_hook_non_stop_turn_ends_mark_waiting(repo: TestRepo) {
    let root = repo.root_path();
    for payload in [
        r#"{"hook_event_name":"StopFailure","error":"rate_limit"}"#,
        r#"{"hook_event_name":"Interrupt","source":"user","reason":"stop","via":"terminal"}"#,
    ] {
        run_hook(
            &repo,
            root,
            root,
            r#"{"hook_event_name":"UserPromptSubmit"}"#,
        );
        assert_eq!(activity_marker(&repo, root), "🤖");

        let output = run_hook(&repo, root, root, payload);
        assert!(output.status.success(), "{payload}: {output:?}");
        assert!(output.stderr.is_empty(), "{payload}: {output:?}");
        assert_eq!(activity_marker(&repo, root), "💬", "{payload}");
    }
}

/// Answering a permission prompt or a question lets the turn go on with no new
/// prompt. The tool batch that then completes marks the session working again
/// (#2916). The `Notification` Claude Code sends while the prompt waits doesn't
/// get in the way.
#[rstest]
#[case::permission(r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash"}"#)]
#[case::question(r#"{"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion"}"#)]
fn test_claude_hook_answered_prompt_marks_working(repo: TestRepo, #[case] prompt: &str) {
    let root = repo.root_path();
    let marker_after = |payload: &str| {
        let output = run_hook(&repo, root, root, payload);
        assert!(output.status.success(), "{payload}: {output:?}");
        assert!(output.stderr.is_empty(), "{payload}: {output:?}");
        activity_marker(&repo, root)
    };

    assert_eq!(
        marker_after(r#"{"hook_event_name":"UserPromptSubmit"}"#),
        "🤖"
    );
    assert_eq!(marker_after(prompt), "💬");
    let notification = r#"{"hook_event_name":"Notification","message":"needs permission"}"#;
    assert_eq!(marker_after(notification), "💬");
    assert_eq!(
        marker_after(r#"{"hook_event_name":"PostToolBatch","tool_calls":[]}"#),
        "🤖"
    );
    assert_eq!(marker_after(notification), "💬");
}

/// A tool batch marks a session working only when it comes from whoever the
/// prompt was holding up. One from another subagent must not hide the prompt,
/// one whose turn has ended must not mark it working, and none replaces a marker
/// the user chose.
#[rstest]
fn test_claude_hook_tool_batch_leaves_other_markers(repo: TestRepo) {
    let root = repo.root_path();
    let marker_after = |payload: &str| {
        let output = run_hook(&repo, root, root, payload);
        assert!(output.status.success(), "{payload}: {output:?}");
        activity_marker(&repo, root)
    };
    let main_batch = r#"{"hook_event_name":"PostToolBatch","session_id":"s"}"#;
    let subagent_batch = r#"{"hook_event_name":"PostToolBatch","session_id":"s","agent_id":"a"}"#;
    let main_prompt = r#"{"hook_event_name":"PermissionRequest","session_id":"s"}"#;
    let subagent_prompt =
        r#"{"hook_event_name":"PermissionRequest","session_id":"s","agent_id":"a"}"#;

    assert_eq!(marker_after(main_batch), "");

    assert_eq!(marker_after(main_prompt), "💬");
    assert_eq!(marker_after(subagent_batch), "💬");
    assert_eq!(marker_after(main_batch), "🤖");

    assert_eq!(marker_after(subagent_prompt), "💬");
    assert_eq!(marker_after(main_batch), "💬");
    assert_eq!(marker_after(subagent_batch), "🤖");

    // Two at once: the answered one doesn't hide the other.
    assert_eq!(marker_after(main_prompt), "💬");
    assert_eq!(marker_after(subagent_prompt), "💬");
    assert_eq!(marker_after(subagent_batch), "💬");
    assert_eq!(marker_after(main_batch), "🤖");

    assert_eq!(marker_after(main_prompt), "💬");
    assert_eq!(marker_after(r#"{"hook_event_name":"Stop"}"#), "💬");
    assert_eq!(marker_after(main_batch), "💬");

    // A background subagent's prompt outlasts the session's turn.
    assert_eq!(marker_after(subagent_prompt), "💬");
    assert_eq!(marker_after(r#"{"hook_event_name":"Stop"}"#), "💬");
    assert_eq!(marker_after(subagent_batch), "🤖");

    repo.set_marker("main", "🚧");
    assert_eq!(marker_after(main_batch), "🚧");
}

/// Claude Code doesn't wait for one marker hook before it starts the next. Two
/// at once, here two subagents that finish together, both count.
#[rstest]
fn test_claude_hook_concurrent_events_all_count(repo: TestRepo) {
    let root = repo.root_path();
    let run_at_once = |event: &str| {
        std::thread::scope(|scope| {
            for agent in ["a", "b", "c", "d"] {
                let payload = format!(
                    r#"{{"hook_event_name":"{event}","session_id":"s","agent_id":"{agent}"}}"#
                );
                let repo = &repo;
                scope.spawn(move || {
                    let output = run_hook(repo, root, root, &payload);
                    assert!(output.status.success(), "{payload}: {output:?}");
                });
            }
        });
        activity_marker(&repo, root)
    };

    assert_eq!(run_at_once("PermissionRequest"), "💬");
    let stored = repo.git_output(&["config", "worktrunk.state.main.marker"]);
    assert_eq!(stored.matches("agent_id").count(), 4, "{stored}");

    assert_eq!(run_at_once("PostToolBatch"), "🤖");
}

/// A marker that can't be set never fails the hook.
#[rstest]
fn test_claude_hook_marker_failure_succeeds(repo: TestRepo) {
    let missing = repo.home_path().join("missing");
    let output = run_hook(
        &repo,
        repo.root_path(),
        &missing,
        r#"{"hook_event_name":"Notification","message":"waiting"}"#,
    );
    assert!(output.status.success());
    assert_eq!(stdout(&output), "");
}

/// The marker events run as async hooks, so writes from sessions in other
/// worktrees can overlap and hold `config.lock`. A write that finds the lock
/// held waits for it rather than dropping the marker.
#[rstest]
fn test_claude_hook_marker_waits_for_config_lock(repo: TestRepo) {
    let root = repo.root_path();
    let mut cmd = repo.wt_command();
    cmd.env("CLAUDE_PROJECT_DIR", root)
        .args(["config", "plugins", "claude", "hook"]);
    let output = output_with_config_lock_held(&repo, cmd, br#"{"hook_event_name":"Stop"}"#);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(activity_marker(&repo, root), "💬");
}

/// A detached worktree has no branch to attach a marker to.
#[rstest]
fn test_claude_hook_marker_detached_worktree(repo: TestRepo) {
    let root = repo.root_path();
    let prompt = run_hook(
        &repo,
        root,
        root,
        r#"{"hook_event_name":"UserPromptSubmit"}"#,
    );
    assert!(prompt.status.success(), "{prompt:?}");
    assert_eq!(activity_marker(&repo, root), "🤖");

    repo.run_git(&["checkout", "--detach"]);
    let output = run_hook(&repo, root, root, r#"{"hook_event_name":"Stop"}"#);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(stdout(&output), "");

    repo.run_git(&["checkout", "main"]);
    assert_eq!(activity_marker(&repo, root), "🤖");
}

/// `PermissionRequest` answers an `EnterWorktree` into a managed worktree with
/// the allow decision and leaves the marker unset; any other request prints
/// nothing, so the dialog stays, and marks the session 💬 while it waits.
#[rstest]
fn test_claude_hook_permission_request(mut repo: TestRepo) {
    let feature = repo.add_worktree("feature");
    let root = repo.root_path().to_path_buf();
    let request = |tool: &str, tool_input: serde_json::Value| {
        serde_json::json!({
            "hook_event_name": "PermissionRequest",
            "tool_name": tool,
            "cwd": root,
            "tool_input": tool_input,
        })
        .to_string()
    };

    let allowed = run_hook(
        &repo,
        &root,
        &root,
        &request("EnterWorktree", serde_json::json!({ "path": feature })),
    );
    assert!(allowed.status.success(), "{allowed:?}");
    let decision: serde_json::Value = serde_json::from_slice(&allowed.stdout).unwrap();
    assert_eq!(
        decision["hookSpecificOutput"]["decision"]["behavior"],
        "allow"
    );
    assert_eq!(activity_marker(&repo, &root), "");

    for (tool, tool_input) in [
        ("Bash", serde_json::json!({ "command": "ls" })),
        ("EnterWorktree", serde_json::json!({})),
    ] {
        run_hook(&repo, &root, &root, r#"{"hook_event_name":"SessionEnd"}"#);
        let declined = run_hook(&repo, &root, &root, &request(tool, tool_input));
        assert!(declined.status.success(), "{declined:?}");
        assert_eq!(stdout(&declined), "");
        assert_eq!(activity_marker(&repo, &root), "💬");
    }
}

/// `WorktreeCreate` prints the new worktree's path; a failed create exits
/// nonzero with nothing on stdout, so Claude Code reports wt's error rather
/// than a successful hook with no path (#3545). Without `CLAUDE_PROJECT_DIR`
/// the hook creates from its own cwd. A name whose branch already exists
/// reopens it, as `claude --worktree <name>` does for a kept worktree (#4486).
#[rstest]
fn test_claude_hook_worktree_create(repo: TestRepo) {
    let root = repo.root_path().to_path_buf();
    let payload = r#"{"hook_event_name":"WorktreeCreate","name":"agent-task"}"#;

    let created = run_hook_without_project_dir(&repo, &root, payload);
    assert!(created.status.success(), "{created:?}");
    let path = stdout(&created);
    let path = Path::new(path.trim_end());
    assert!(path.join(".git").exists(), "no worktree at {path:?}");
    assert!(path.ends_with("repo.agent-task"), "{path:?}");

    let reopened = run_hook(&repo, &root, &root, payload);
    assert!(reopened.status.success(), "{reopened:?}");
    assert_eq!(Path::new(stdout(&reopened).trim_end()), path);

    let outside = repo.home_path().to_path_buf();
    let failed = run_hook(&repo, &outside, &outside, payload);
    assert!(!failed.status.success());
    assert_eq!(stdout(&failed), "");
}

/// `WorktreeRemove` resolves against the path Claude Code hands it, even when
/// the session's project dir is no repository at all (#3754), and keeps an
/// unmerged branch rather than force-deleting it (#2939).
#[rstest]
fn test_claude_hook_worktree_remove(mut repo: TestRepo) {
    let feature = repo.add_worktree("feature");
    repo.commit_in_worktree(&feature, "work.txt", "work", "unpushed work");
    let outside = repo.home_path().to_path_buf();

    let payload = serde_json::json!({
        "hook_event_name": "WorktreeRemove",
        "worktree_path": feature,
    });
    let output = run_hook(&repo, &outside, &outside, &payload.to_string());
    assert!(output.status.success(), "{output:?}");
    assert!(!feature.exists());
    let branches = repo
        .git_command()
        .args(["branch", "--list", "feature"])
        .run()
        .unwrap();
    assert!(String::from_utf8_lossy(&branches.stdout).contains("feature"));

    // A path that is already gone is nothing to remove.
    let again = run_hook(&repo, &outside, &outside, &payload.to_string());
    assert!(again.status.success());
}

/// `WorktreeCreate` prints the worktree's resolved path. Claude Code refuses a
/// hook answer that goes through a symlink inside the project, so a
/// `worktree-path` under a symlinked directory in the repository must not
/// reach it in templated form (#4812).
#[cfg(unix)]
#[rstest]
fn test_claude_hook_worktree_create_resolves_symlink(repo: TestRepo) {
    let root = repo.root_path().to_path_buf();
    let target = repo.home_path().join("real-worktrees");
    std::fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, root.join(".worktrees")).unwrap();
    repo.write_test_config(
        r#"worktree-path = "{{ repo_path }}/.worktrees/{{ branch | sanitize }}"
"#,
    );

    let payload = r#"{"hook_event_name":"WorktreeCreate","name":"agent-task"}"#;
    let created = run_hook(&repo, &root, &root, payload);
    assert!(created.status.success(), "{created:?}");
    let printed = stdout(&created);
    let printed = Path::new(printed.trim_end());
    let expected = dunce::canonicalize(target.join("agent-task")).unwrap();
    assert_eq!(printed, expected);
}

/// `WorktreeCreate` creates in the repository of the payload's `cwd`, where
/// the session is working, not in `CLAUDE_PROJECT_DIR`, where it launched: a
/// session that launched elsewhere and entered one of this repository's
/// worktrees creates beside it (#4979).
#[rstest]
fn test_claude_hook_worktree_create_follows_cwd(mut repo: TestRepo) {
    let feature = repo.add_worktree("feature");
    let launch = repo.home_path().join("launch");
    std::fs::create_dir_all(&launch).unwrap();
    let payload = serde_json::json!({
        "hook_event_name": "WorktreeCreate",
        "name": "agent-task",
        "cwd": feature,
    });

    let created = run_hook(&repo, &feature, &launch, &payload.to_string());
    assert!(created.status.success(), "{created:?}");
    let path = stdout(&created);
    let path = Path::new(path.trim_end());
    assert!(path.join(".git").exists(), "no worktree at {path:?}");
    assert!(path.ends_with("repo.agent-task"), "{path:?}");
}

/// A payload `cwd` in no repository, as after a shell `cd` out of the
/// repository, falls back to `CLAUDE_PROJECT_DIR` rather than failing (#3453).
#[rstest]
fn test_claude_hook_worktree_create_cwd_outside_repo(repo: TestRepo) {
    let root = repo.root_path().to_path_buf();
    let outside = repo.home_path().join("papers");
    std::fs::create_dir_all(&outside).unwrap();
    let payload = serde_json::json!({
        "hook_event_name": "WorktreeCreate",
        "name": "agent-task",
        "cwd": outside,
    });

    let created = run_hook(&repo, &outside, &root, &payload.to_string());
    assert!(created.status.success(), "{created:?}");
    let path = stdout(&created);
    let path = Path::new(path.trim_end());
    assert!(path.join(".git").exists(), "no worktree at {path:?}");
    assert!(path.ends_with("repo.agent-task"), "{path:?}");
}
