#![cfg(all(unix, feature = "shell-integration-tests"))]
//! PTY-based tests for interactive approval prompts
//!
//! These tests verify the approval workflow in a real PTY environment where stdin is a TTY.
//! This allows testing the actual interactive prompt behavior that users experience.
//!
//! Note: These tests are separate from `approval_ui.rs` because they require PTY setup
//! to simulate interactive terminals. The non-PTY tests in `approval_ui.rs` verify the
//! error case (non-TTY environments).

use crate::common::pty::{
    build_pty_command, exec_cmd_in_pty, exec_cmd_in_pty_prompted, exec_cmd_in_pty_prompted_with,
};
use crate::common::{TestRepo, add_pty_binary_path_filters, add_pty_filters, repo, wt_bin};
use ansi_str::AnsiStr;
use insta::assert_snapshot;
use rstest::rstest;
use std::path::Path;

/// Execute wt in a PTY, waiting for the approval prompt before sending input.
fn exec_wt_in_pty(
    repo: &TestRepo,
    args: &[&str],
    env_vars: &[(String, String)],
    input: &str,
) -> (String, i32) {
    exec_wt_in_pty_cwd(repo.root_path(), args, env_vars, input)
}

/// Execute wt in a PTY from a specific directory.
fn exec_wt_in_pty_cwd(
    cwd: &Path,
    args: &[&str],
    env_vars: &[(String, String)],
    input: &str,
) -> (String, i32) {
    let cmd = build_pty_command(wt_bin().to_str().unwrap(), args, cwd, env_vars, None);
    exec_cmd_in_pty_prompted(cmd, &[input], "[y/N")
}

/// Create insta settings for approval PTY tests.
///
/// Uses shared PTY filters plus test-specific normalizations for config file paths.
fn approval_pty_settings(repo: &TestRepo) -> insta::Settings {
    let mut settings = crate::common::setup_snapshot_settings(repo);

    // Add PTY-specific filters (CRLF, ^D, ANSI resets)
    add_pty_filters(&mut settings);

    // Binary path normalization
    add_pty_binary_path_filters(&mut settings);

    // Config paths specific to these tests
    settings.add_filter(r"/var/folders/[^\s]+/test-config\.toml", "[CONFIG]");

    settings
}

/// Decline-path regression: a declined approval prompt prints its own "Commands declined,
/// …" line; the downstream commit/squash phase must not also print
/// "Skipping pre-commit hooks (--no-hooks)" — the user didn't pass that flag.
fn assert_no_spurious_no_hooks(output: &str) {
    assert!(
        !output.contains("--no-hooks"),
        "Declined approval should not produce a spurious '(--no-hooks)' line. Output:\n{output}"
    );
}

/// Get test env vars with shell integration configured.
///
/// This adds SHELL=/bin/zsh to the env vars, which is needed because:
/// - Tests write to .zshrc to simulate configured shell integration
/// - scan_shell_configs() uses $SHELL to determine which config file to check
/// - Without this, CI (which has SHELL=/bin/bash) wouldn't find the .zshrc config
fn test_env_vars_with_shell(repo: &TestRepo) -> Vec<(String, String)> {
    let mut env_vars = repo.test_env_vars();
    env_vars.push(("SHELL".to_string(), "/bin/zsh".to_string()));
    env_vars
}

#[rstest]
fn test_approval_prompt_accept(repo: TestRepo) {
    // Remove origin so worktrunk uses directory name as project identifier
    repo.run_git(&["remote", "remove", "origin"]);

    repo.write_project_config(r#"pre-start = "echo 'test command'""#);
    repo.commit("Add config");

    // Configure shell integration so the shell-install prompt stays out of the output
    repo.configure_shell_integration();
    let env_vars = test_env_vars_with_shell(&repo);
    let (output, exit_code) = exec_wt_in_pty(
        &repo,
        &["switch", "--create", "test-approve"],
        &env_vars,
        "y\n",
    );

    assert_eq!(exit_code, 0);
    approval_pty_settings(&repo).bind(|| {
        assert_snapshot!("approval_prompt_accept", &output);
    });
}

/// `yes` accepts the approval prompt, as it does every other `[y/N]` prompt.
#[rstest]
fn test_approval_prompt_accepts_yes(repo: TestRepo) {
    repo.run_git(&["remote", "remove", "origin"]);
    let marker = repo.root_path().parent().unwrap().join("approved-marker");
    repo.write_project_config(&format!(
        r#"pre-start = "echo ran > '{}'""#,
        marker.display()
    ));
    repo.commit("Add config");

    repo.configure_shell_integration();
    let env_vars = test_env_vars_with_shell(&repo);
    let (output, exit_code) = exec_wt_in_pty(
        &repo,
        &["switch", "--create", "test-approve-yes"],
        &env_vars,
        "yes\n",
    );

    assert_eq!(exit_code, 0, "{output}");
    assert!(marker.exists(), "approved hook should run: {output}");
}

/// Ctrl-D is no answer. Declining runs the command without its hooks, so taking
/// end of input for a refusal would go ahead with something nobody chose.
#[rstest]
fn test_approval_prompt_end_of_input(repo: TestRepo) {
    repo.run_git(&["remote", "remove", "origin"]);
    repo.write_project_config(r#"pre-start = "echo 'test command'""#);
    repo.commit("Add config");

    let env_vars = test_env_vars_with_shell(&repo);
    let (output, exit_code) = exec_wt_in_pty(
        &repo,
        &["switch", "--create", "unanswered"],
        &env_vars,
        "\x04",
    );

    assert_eq!(exit_code, 2, "{output}");
    assert!(output.contains("Input ended before an answer"), "{output}");
    assert!(
        repo.git_output(&["branch", "--list", "unanswered"])
            .is_empty()
    );
}

#[rstest]
fn test_approval_prompt_decline(repo: TestRepo) {
    // Remove origin so worktrunk uses directory name as project identifier
    repo.run_git(&["remote", "remove", "origin"]);

    repo.write_project_config(r#"pre-start = "echo 'test command'""#);
    repo.commit("Add config");

    // Configure shell integration so the shell-install prompt stays out of the output
    repo.configure_shell_integration();
    let env_vars = test_env_vars_with_shell(&repo);
    let (output, exit_code) = exec_wt_in_pty(
        &repo,
        &["switch", "--create", "test-decline"],
        &env_vars,
        "n\n",
    );

    assert_eq!(exit_code, 0);
    approval_pty_settings(&repo).bind(|| {
        assert_snapshot!("approval_prompt_decline", &output);
    });
}

/// Declining an alias prompt prevents the project command from running.
#[rstest]
fn test_alias_approval_decline(mut repo: TestRepo) {
    repo.write_project_config(
        r#"
[aliases]
deploy = "touch alias-ran"
"#,
    );
    repo.commit("Add alias config");
    let feature_path = repo.add_worktree("feature");
    let marker = feature_path.join("alias-ran");
    assert!(!marker.exists());

    let (output, exit_code) = exec_wt_in_pty_cwd(
        &feature_path,
        &["step", "deploy"],
        &repo.test_env_vars(),
        "n\n",
    );
    assert_eq!(exit_code, 0, "{output}");
    assert!(!marker.exists(), "Declined alias must not run");
    approval_pty_settings(&repo).bind(|| {
        assert_snapshot!("alias_approval_decline", &output);
    });

    let approved = repo
        .wt_command()
        .args(["--yes", "step", "deploy"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(approved.status.success(), "{approved:?}");
    assert!(marker.exists(), "Explicitly approved alias must run");
}

#[rstest]
fn test_approval_prompt_multiple_commands(repo: TestRepo) {
    // Remove origin so worktrunk uses directory name as project identifier
    repo.run_git(&["remote", "remove", "origin"]);

    repo.write_project_config(
        r#"pre-start = [
    {first = "echo 'First command'"},
    {second = "echo 'Second command'"},
    {third = "echo 'Third command'"},
]
"#,
    );
    repo.commit("Add config");

    // Configure shell integration so the shell-install prompt stays out of the output
    repo.configure_shell_integration();
    let env_vars = test_env_vars_with_shell(&repo);
    let (output, exit_code) = exec_wt_in_pty(
        &repo,
        &["switch", "--create", "test-multi"],
        &env_vars,
        "y\n",
    );

    assert_eq!(exit_code, 0);
    approval_pty_settings(&repo).bind(|| {
        assert_snapshot!("approval_prompt_multiple_commands", &output);
    });
}

/// An approval that can't be saved warns and still runs the command.
#[rstest]
fn test_approval_prompt_save_error(repo: TestRepo) {
    // Remove origin so worktrunk uses directory name as project identifier
    repo.run_git(&["remote", "remove", "origin"]);

    repo.write_project_config(r#"pre-start = "echo 'test command'""#);
    repo.commit("Add config");

    repo.configure_shell_integration();

    // A regular file where the approvals directory would go: creating the
    // directory fails without relying on permission bits, which root ignores.
    let blocker = repo.home_path().join("approvals-blocker");
    std::fs::write(&blocker, "").unwrap();
    let mut env_vars = test_env_vars_with_shell(&repo);
    env_vars.push((
        "WORKTRUNK_APPROVALS_PATH".to_string(),
        blocker.join("approvals.toml").display().to_string(),
    ));
    let (output, exit_code) = exec_wt_in_pty(
        &repo,
        &["switch", "--create", "test-permission"],
        &env_vars,
        "y\n",
    );

    assert_eq!(
        exit_code, 0,
        "Command should succeed even when saving approval fails"
    );
    assert!(
        output.contains("Failed to save command approval"),
        "Should show save error warning"
    );
    assert!(
        output.contains("Approval will be requested again next time"),
        "Should show hint about approval being requested again"
    );
    assert!(
        output.contains("test command"),
        "Command should still execute despite save failure"
    );
    approval_pty_settings(&repo).bind(|| {
        assert_snapshot!("approval_prompt_save_error", &output);
    });
}

#[rstest]
fn test_approval_prompt_named_commands(repo: TestRepo) {
    // Remove origin so worktrunk uses directory name as project identifier
    repo.run_git(&["remote", "remove", "origin"]);

    repo.write_project_config(
        r#"pre-start = [
    {install = "echo 'Installing dependencies...'"},
    {build = "echo 'Building project...'"},
    {test = "echo 'Running tests...'"},
]
"#,
    );
    repo.commit("Add config");

    // Configure shell integration so the shell-install prompt stays out of the output
    repo.configure_shell_integration();
    let env_vars = test_env_vars_with_shell(&repo);
    let (output, exit_code) = exec_wt_in_pty(
        &repo,
        &["switch", "--create", "test-named"],
        &env_vars,
        "y\n",
    );

    assert_eq!(exit_code, 0);
    assert!(
        output.contains("install") && output.contains("Installing dependencies"),
        "Should show command name 'install' and execute it"
    );
    assert!(
        output.contains("build") && output.contains("Building project"),
        "Should show command name 'build' and execute it"
    );
    assert!(
        output.contains("test") && output.contains("Running tests"),
        "Should show command name 'test' and execute it"
    );
    approval_pty_settings(&repo).bind(|| {
        assert_snapshot!("approval_prompt_named_commands", &output);
    });
}

#[rstest]
fn test_approval_prompt_mixed_approved_unapproved_accept(repo: TestRepo) {
    // Remove origin so worktrunk uses directory name as project identifier
    repo.run_git(&["remote", "remove", "origin"]);

    repo.write_project_config(
        r#"pre-start = [
    {first = "echo 'First command'"},
    {second = "echo 'Second command'"},
    {third = "echo 'Third command'"},
]
"#,
    );
    repo.commit("Add config");

    // Pre-approve the second command
    repo.write_test_approvals(&format!(
        r#"[projects.'{}']
approved-commands = ["echo 'Second command'"]
"#,
        repo.project_id()
    ));

    // Configure shell integration so the shell-install prompt stays out of the output
    repo.configure_shell_integration();
    let env_vars = test_env_vars_with_shell(&repo);
    let (output, exit_code) = exec_wt_in_pty(
        &repo,
        &["switch", "--create", "test-mixed-accept"],
        &env_vars,
        "y\n",
    );

    assert_eq!(exit_code, 0);

    assert!(
        output
            .ansi_strip()
            .contains("needs approval to execute 2 commands"),
        "Should show 2 unapproved commands in prompt. Output:\n{output}"
    );
    assert!(
        output.contains("First command"),
        "Should execute first command"
    );
    assert!(
        output.contains("Second command"),
        "Should execute pre-approved second command"
    );
    assert!(
        output.contains("Third command"),
        "Should execute third command"
    );
    approval_pty_settings(&repo).bind(|| {
        assert_snapshot!("approval_prompt_mixed_approved_unapproved_accept", &output);
    });
}

#[rstest]
fn test_approval_prompt_mixed_approved_unapproved_decline(repo: TestRepo) {
    // Remove origin so worktrunk uses directory name as project identifier
    repo.run_git(&["remote", "remove", "origin"]);

    repo.write_project_config(
        r#"pre-start = [
    {first = "echo 'First command'"},
    {second = "echo 'Second command'"},
    {third = "echo 'Third command'"},
]
"#,
    );
    repo.commit("Add config");

    // Pre-approve the second command
    repo.write_test_approvals(&format!(
        r#"[projects.'{}']
approved-commands = ["echo 'Second command'"]
"#,
        repo.project_id()
    ));

    // Configure shell integration so the shell-install prompt stays out of the output
    repo.configure_shell_integration();
    let env_vars = test_env_vars_with_shell(&repo);
    let (output, exit_code) = exec_wt_in_pty(
        &repo,
        &["switch", "--create", "test-mixed-decline"],
        &env_vars,
        "n\n",
    );

    assert_eq!(
        exit_code, 0,
        "Command should succeed even when declined (worktree still created)"
    );
    assert!(
        output
            .ansi_strip()
            .contains("needs approval to execute 2 commands"),
        "Should show only 2 unapproved commands in prompt (not 3). Output:\n{output}"
    );
    // When declined, ALL commands are skipped (including pre-approved ones)
    assert!(
        output.contains("Commands declined"),
        "Should show 'Commands declined' message"
    );
    // Commands appear in the prompt, but should not be executed
    // Check for "Running pre-start" which indicates execution
    assert!(
        !output.contains("Running pre-start"),
        "Should NOT execute any commands when declined"
    );
    assert!(
        output.contains("Created branch") && output.contains("and worktree"),
        "Should still create worktree even when commands declined"
    );
    approval_pty_settings(&repo).bind(|| {
        assert_snapshot!("approval_prompt_mixed_approved_unapproved_decline", &output);
    });
}

#[rstest]
fn test_approval_prompt_remove_decline(repo: TestRepo) {
    // Remove origin so worktrunk uses directory name as project identifier
    repo.run_git(&["remote", "remove", "origin"]);

    // Add pre-remove hook before creating the worktree so the new worktree
    // inherits the committed config — each worktree's `.config/wt.toml` stands
    // alone, with no fallback to the primary worktree's.
    repo.write_project_config(r#"pre-remove = "echo 'pre-remove hook'""#);
    repo.commit("Add pre-remove config");

    // Create a worktree to remove
    let output = repo
        .wt_command()
        .args(["switch", "--create", "to-remove", "--yes"])
        .output()
        .unwrap();
    assert!(output.status.success(), "Initial switch should succeed");

    // Configure shell integration
    repo.configure_shell_integration();
    let env_vars = test_env_vars_with_shell(&repo);

    // Decline the approval prompt
    let (output, exit_code) = exec_wt_in_pty(&repo, &["remove", "to-remove"], &env_vars, "n\n");

    assert_eq!(
        exit_code, 0,
        "Remove should succeed even when hooks declined"
    );
    assert!(
        output.contains("Commands declined"),
        "Should show 'Commands declined' message"
    );
    approval_pty_settings(&repo).bind(|| {
        assert_snapshot!("approval_prompt_remove_decline", &output);
    });
}

#[rstest]
fn test_approval_prompt_step_commit_decline(mut repo: TestRepo) {
    // Remove origin so worktrunk uses directory name as project identifier
    repo.run_git(&["remote", "remove", "origin"]);

    // Add pre-commit hook to project config and commit it
    repo.write_project_config(r#"pre-commit = "echo 'pre-commit hook'""#);
    repo.commit("Add pre-commit config");

    // Create a feature worktree
    let feature_wt = repo.add_worktree("feature-commit");

    // Make dirty changes in the feature worktree
    std::fs::write(feature_wt.join("new-file.txt"), "new content").unwrap();

    // Configure LLM commit generation
    repo.write_test_config(
        r#"
[commit.generation]
command = "cat >/dev/null && echo 'feat: test commit message'"
"#,
    );

    let env_vars = test_env_vars_with_shell(&repo);

    // Decline the pre-commit hook approval prompt
    let (output, exit_code) =
        exec_wt_in_pty_cwd(&feature_wt, &["step", "commit"], &env_vars, "n\n");

    assert_eq!(
        exit_code, 0,
        "Commit should succeed even when hooks declined. Output:\n{output}"
    );
    assert!(
        output.contains("Commands declined"),
        "Should show 'Commands declined' message. Output:\n{output}"
    );
    assert!(
        output.contains("committing without hooks"),
        "Should indicate commit proceeds without hooks. Output:\n{output}"
    );
    assert_no_spurious_no_hooks(&output);
}

#[rstest]
fn test_approval_prompt_step_squash_decline(mut repo: TestRepo) {
    // Remove origin so worktrunk uses directory name as project identifier
    repo.run_git(&["remote", "remove", "origin"]);

    // Add pre-commit hook to project config and commit it
    repo.write_project_config(r#"pre-commit = "echo 'pre-commit hook'""#);
    repo.commit("Add pre-commit config");

    // Create a feature worktree with multiple commits ahead of main
    let feature_wt = repo.add_worktree("feature-squash");
    repo.commit_in_worktree(&feature_wt, "file1.txt", "content 1", "feat: first change");
    repo.commit_in_worktree(&feature_wt, "file2.txt", "content 2", "feat: second change");

    // Configure LLM commit generation
    repo.write_test_config(
        r#"
[commit.generation]
command = "cat >/dev/null && echo 'feat: squashed commit message'"
"#,
    );

    let env_vars = test_env_vars_with_shell(&repo);

    // Decline the pre-commit hook approval prompt
    let (output, exit_code) =
        exec_wt_in_pty_cwd(&feature_wt, &["step", "squash"], &env_vars, "n\n");

    assert_eq!(
        exit_code, 0,
        "Squash should succeed even when hooks declined. Output:\n{output}"
    );
    assert!(
        output.contains("Commands declined"),
        "Should show 'Commands declined' message. Output:\n{output}"
    );
    assert!(
        output.contains("squashing without hooks"),
        "Should indicate squash proceeds without hooks. Output:\n{output}"
    );
    assert_no_spurious_no_hooks(&output);
}

/// `wt merge` with a pre-commit hook + dirty worktree: declining the approval
/// prompt should print only "Commands declined, continuing merge", not also
/// "Skipping pre-commit hooks (--no-hooks)" from the commit phase.
#[rstest]
fn test_approval_prompt_merge_decline_no_spurious_skip(mut repo: TestRepo) {
    // Remove origin so worktrunk uses directory name as project identifier
    repo.run_git(&["remote", "remove", "origin"]);

    // Add pre-commit hook to project config and commit it
    repo.write_project_config(r#"pre-commit = "echo 'pre-commit hook'""#);
    repo.commit("Add pre-commit config");

    // Create a feature worktree with a dirty change so the merge runs the commit phase
    let feature_wt = repo.add_worktree("feature-merge-decline");
    std::fs::write(feature_wt.join("new-file.txt"), "new content").unwrap();

    // Configure LLM commit generation so the commit phase has a message to use
    repo.write_test_config(
        r#"
[commit.generation]
command = "cat >/dev/null && echo 'feat: test commit message'"
"#,
    );

    let env_vars = test_env_vars_with_shell(&repo);

    // Decline the approval prompt
    let (output, exit_code) = exec_wt_in_pty_cwd(&feature_wt, &["merge"], &env_vars, "n\n");

    assert_eq!(
        exit_code, 0,
        "Merge should succeed even when hooks declined. Output:\n{output}"
    );
    assert!(
        output.contains("Commands declined, continuing merge"),
        "Should show merge-specific decline message. Output:\n{output}"
    );
    assert_no_spurious_no_hooks(&output);
}

/// Declining a project's `pre-switch` hook declines the switch's other hooks
/// too: no second prompt, and no `pre-start`, whether the user's or the project's.
#[rstest]
fn test_approval_prompt_pre_switch_decline_skips_later_hooks(repo: TestRepo) {
    repo.run_git(&["remote", "remove", "origin"]);
    let marker = repo.root_path().join("hook-ran.txt");
    let marker_str = marker.display().to_string();
    repo.write_project_config(&format!(
        r#"pre-switch = "echo project-pre-switch >> {marker_str}"
pre-start = "echo project-pre-start >> {marker_str}"
"#
    ));
    repo.commit("Add project hooks");
    repo.write_test_config(&format!(
        r#"pre-start = "echo user-pre-start >> {marker_str}""#
    ));

    let env_vars = test_env_vars_with_shell(&repo);
    let (output, exit_code) = exec_wt_in_pty(
        &repo,
        &["switch", "--create", "feature-decline", "--no-cd"],
        &env_vars,
        "n\n",
    );

    assert_eq!(
        exit_code, 0,
        "the switch should go ahead. Output:\n{output}"
    );
    assert!(
        output.contains("Commands declined, switching without hooks"),
        "Output:\n{output}"
    );
    assert_eq!(output.matches("[y/N").count(), 1, "Output:\n{output}");
    assert!(
        !marker.exists(),
        "no hook should have run: {:?}",
        std::fs::read_to_string(&marker)
    );
}

/// Project commit-message append must be approved before the LLM sees it.
///
/// Accept → the fragment is included in the prompt the LLM receives.
#[rstest]
fn test_commit_template_append_approval_accept(mut repo: TestRepo) {
    // Remove origin so worktrunk uses directory name as project identifier.
    repo.run_git(&["remote", "remove", "origin"]);

    repo.write_project_config(
        r#"
[commit.generation]
template-append = "Use conventional commits"
"#,
    );
    repo.commit("Add project commit append");

    let feature_wt = repo.add_worktree("feature-guidance-accept");
    std::fs::write(feature_wt.join("new-file.txt"), "new content").unwrap();

    // Sink the LLM prompt to a file so we can confirm the guidance reached it.
    let prompt_capture = repo.root_path().join("captured-prompt.txt");
    let prompt_capture_str = prompt_capture.display().to_string();
    repo.write_test_config(&format!(
        r#"
[commit.generation]
command = "tee {prompt_capture_str} > /dev/null && echo 'feat: accept guidance'"
"#
    ));

    let env_vars = test_env_vars_with_shell(&repo);

    let (output, exit_code) =
        exec_wt_in_pty_cwd(&feature_wt, &["step", "commit"], &env_vars, "y\n");

    assert_eq!(
        exit_code, 0,
        "Commit should succeed when guidance approved. Output:\n{output}"
    );
    assert!(
        output.contains("commit-template-append"),
        "Approval prompt should label the append phase. Output:\n{output}"
    );
    assert!(
        output.contains("Use conventional commits"),
        "Approval prompt should display the append text. Output:\n{output}"
    );

    let captured = std::fs::read_to_string(&prompt_capture).expect("captured prompt");
    assert!(
        captured.contains("<project-guidance>") && captured.contains("Use conventional commits"),
        "Append should be sent to the LLM inside <project-guidance>. Captured:\n{captured}"
    );

    // Second run: the fragment is already approved, so it must NOT re-prompt
    // — exercises the `is_command_approved` cache-hit path in
    // `approve_commit_template_append`.
    std::fs::write(feature_wt.join("second.txt"), "more content").unwrap();
    let cmd = build_pty_command(
        wt_bin().to_str().unwrap(),
        &["step", "commit"],
        &feature_wt,
        &env_vars,
        None,
    );
    let (output2, exit2) = exec_cmd_in_pty(cmd, "");
    assert_eq!(
        exit2, 0,
        "Second commit should succeed without re-prompting. Output:\n{output2}"
    );
    assert!(
        !output2.contains("Allow and remember?"),
        "Already-approved append must not prompt again. Output:\n{output2}"
    );
    let captured2 = std::fs::read_to_string(&prompt_capture).expect("captured prompt (2)");
    assert!(
        captured2.contains("<project-guidance>") && captured2.contains("Use conventional commits"),
        "Approved append should still reach the LLM on re-run. Captured:\n{captured2}"
    );
}

/// A dry-run waits for approval before creating its temporary index, so an
/// unattended prompt cannot leave that index eligible for age-based cleanup.
#[rstest]
fn test_commit_dry_run_creates_index_after_approval(repo: TestRepo) {
    repo.write_project_config(
        r#"
[commit.generation]
template-append = "Use conventional commits"
"#,
    );
    repo.commit("Add project commit append");
    std::fs::write(repo.root_path().join("new-file.txt"), "new content").unwrap();
    let index_before = repo.git_output(&["write-tree"]);
    let head_before = repo.git_output(&["rev-parse", "HEAD"]);

    let temp_dir = worktrunk::testing::test_tempdir();
    let prompt_capture = repo.home_path().join("captured-prompt.txt");
    repo.write_test_config(&format!(
        r#"
[commit.generation]
command = "tee {} > /dev/null && echo 'feat: preview guidance'"
"#,
        prompt_capture.display()
    ));
    let mut env_vars = test_env_vars_with_shell(&repo);
    env_vars.push(("TMPDIR".into(), temp_dir.path().display().to_string()));
    env_vars.push(("GIT_PAGER".into(), "cat".into()));
    let cmd = build_pty_command(
        wt_bin().to_str().unwrap(),
        &["step", "commit", "--dry-run"],
        repo.root_path(),
        &env_vars,
        None,
    );
    let mut files_at_approval = Vec::new();
    let (output, exit_code) = exec_cmd_in_pty_prompted_with(cmd, &["y\n"], "[y/N", |_| {
        files_at_approval = std::fs::read_dir(temp_dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
    });

    assert_eq!(exit_code, 0, "Dry-run should succeed. Output:\n{output}");
    assert!(
        files_at_approval.is_empty(),
        "Approval should precede temporary-index creation: {files_at_approval:?}"
    );
    let captured = std::fs::read_to_string(&prompt_capture).unwrap();
    assert!(
        captured.contains("Use conventional commits") && captured.contains("+new content"),
        "Approved guidance and staged changes should reach the LLM:\n{captured}"
    );
    assert_eq!(repo.git_output(&["write-tree"]), index_before);
    assert_eq!(repo.git_output(&["rev-parse", "HEAD"]), head_before);
}

/// Declining the append prompt continues without it — the LLM receives the
/// rest of the prompt as if no project append were configured.
#[rstest]
fn test_commit_template_append_approval_decline(mut repo: TestRepo) {
    repo.run_git(&["remote", "remove", "origin"]);

    repo.write_project_config(
        r#"
[commit.generation]
template-append = "Reference the issue ID"
"#,
    );
    repo.commit("Add project commit append");

    let feature_wt = repo.add_worktree("feature-guidance-decline");
    std::fs::write(feature_wt.join("new-file.txt"), "new content").unwrap();

    let prompt_capture = repo.root_path().join("captured-prompt.txt");
    let prompt_capture_str = prompt_capture.display().to_string();
    repo.write_test_config(&format!(
        r#"
[commit.generation]
command = "tee {prompt_capture_str} > /dev/null && echo 'feat: decline guidance'"
"#
    ));

    let env_vars = test_env_vars_with_shell(&repo);

    let (output, exit_code) =
        exec_wt_in_pty_cwd(&feature_wt, &["step", "commit"], &env_vars, "n\n");

    assert_eq!(
        exit_code, 0,
        "Commit should succeed even when template declined. Output:\n{output}"
    );
    assert!(
        output.contains("Project commit guidance declined"),
        "Should announce that the append was declined. Output:\n{output}"
    );

    let captured = std::fs::read_to_string(&prompt_capture).expect("captured prompt");
    assert!(
        !captured.contains("Reference the issue ID"),
        "Declined append must not reach the LLM. Captured:\n{captured}"
    );
    assert!(
        !captured.contains("<project-guidance>"),
        "No <project-guidance> block when append declined. Captured:\n{captured}"
    );
}

/// `wt merge` gates project hooks and the commit append as two independent
/// approvals: the hook batch first, then the append. Approving both lets the
/// hook run and the append reach the LLM.
#[rstest]
fn test_merge_prompts_hooks_and_append_separately(mut repo: TestRepo) {
    repo.run_git(&["remote", "remove", "origin"]);
    repo.write_project_config(
        r#"
pre-commit = "echo hook-$((40+2))"

[commit.generation]
template-append = "Reference the related issue"
"#,
    );
    repo.commit("Add project config with hook + guidance");

    let feature_wt = repo.add_worktree("feature-merge-bundle");
    std::fs::write(feature_wt.join("new-file.txt"), "new content").unwrap();

    let prompt_capture = repo.root_path().join("captured-prompt.txt");
    let prompt_capture_str = prompt_capture.display().to_string();
    repo.write_test_config(&format!(
        r#"
[commit.generation]
command = "tee {prompt_capture_str} > /dev/null && echo 'feat: bundled'"
"#
    ));

    let env_vars = test_env_vars_with_shell(&repo);

    // Hook batch prompts first, append prompts second — approve each as it
    // appears, so a single combined prompt would leave the second input unsent.
    let cmd = build_pty_command(
        wt_bin().to_str().unwrap(),
        &["merge"],
        &feature_wt,
        &env_vars,
        None,
    );
    let (output, exit_code) = exec_cmd_in_pty_prompted(cmd, &["y\n", "y\n"], "[y/N");

    assert_eq!(
        exit_code, 0,
        "Merge should succeed when both prompts approved. Output:\n{output}"
    );
    assert_eq!(
        output.ansi_strip().matches("Allow and remember?").count(),
        2,
        "Hooks and append should be approved through separate prompts. Output:\n{output}"
    );
    // The command text is `echo hook-$((40+2))`; only running it prints `hook-42`.
    assert!(
        output.contains("hook-42"),
        "Approved pre-commit hook should run. Output:\n{output}"
    );
    assert!(
        output.contains("commit-template-append") && output.contains("Reference the related issue"),
        "Append prompt should list the commit append. Output:\n{output}"
    );

    let captured = std::fs::read_to_string(&prompt_capture).expect("captured prompt");
    assert!(
        captured.contains("<project-guidance>") && captured.contains("Reference the related issue"),
        "Approved append should reach the LLM. Captured:\n{captured}"
    );
}

/// Regression: declining the project commit append must NOT skip
/// already-approved hooks. With the hook approved up front, the only prompt is
/// the append; declining it drops the append while the pre-commit hook still
/// runs and the merge succeeds.
#[rstest]
fn test_merge_decline_append_keeps_approved_hooks(mut repo: TestRepo) {
    repo.run_git(&["remote", "remove", "origin"]);

    // Step 1: project config with only the hook; pre-approve it.
    repo.write_project_config(r#"pre-commit = "echo hook-$((40+2))""#);
    repo.commit("Add pre-commit hook");

    let env_vars = test_env_vars_with_shell(&repo);
    let (add_out, add_exit) =
        exec_wt_in_pty(&repo, &["config", "approvals", "add"], &env_vars, "y\n");
    assert_eq!(
        add_exit, 0,
        "Pre-approving the hook should succeed. Output:\n{add_out}"
    );

    // Step 2: add an unapproved commit append (hook command unchanged, so it
    // stays approved).
    repo.write_project_config(
        r#"pre-commit = "echo hook-$((40+2))"

[commit.generation]
template-append = "Reference the related issue"
"#,
    );
    repo.commit("Add commit append");

    let feature_wt = repo.add_worktree("feature-decline-append");
    std::fs::write(feature_wt.join("new-file.txt"), "new content").unwrap();

    let prompt_capture = repo.root_path().join("captured-prompt.txt");
    let prompt_capture_str = prompt_capture.display().to_string();
    repo.write_test_config(&format!(
        r#"
[commit.generation]
command = "tee {prompt_capture_str} > /dev/null && echo 'feat: decline append'"
"#
    ));

    // Hook is already approved → no hook prompt. The lone prompt is the
    // append; decline it.
    let (output, exit_code) = exec_wt_in_pty_cwd(&feature_wt, &["merge"], &env_vars, "n\n");

    assert_eq!(
        exit_code, 0,
        "Merge should succeed when only the append is declined. Output:\n{output}"
    );
    assert!(
        output.contains("Project commit guidance declined"),
        "Declining the append should be announced. Output:\n{output}"
    );
    // The command text is `echo hook-$((40+2))`; only running it prints
    // `hook-42`, so a skipped hook can't satisfy this.
    assert!(
        output.contains("hook-42"),
        "Already-approved pre-commit hook must still run when the append is \
         declined. Output:\n{output}"
    );
    assert_no_spurious_no_hooks(&output);

    let captured = std::fs::read_to_string(&prompt_capture).expect("captured prompt");
    assert!(
        !captured.contains("<project-guidance>")
            && !captured.contains("Reference the related issue"),
        "Declined append must not reach the LLM. Captured:\n{captured}"
    );
}

/// `wt config approvals add` accepts the prompt — covers the success branch of
/// `add_approvals` after `approve_command_batch` returns Ok(true).
#[rstest]
fn test_config_approvals_add_accept(repo: TestRepo) {
    repo.run_git(&["remote", "remove", "origin"]);
    // Include a project commit append so `add_approvals` also collects the
    // `commit-template-append` entry (covers that branch in add_approvals).
    repo.write_project_config(
        r#"pre-start = "echo 'test command'"

[commit.generation]
template-append = "Use conventional commits"
"#,
    );
    repo.commit("Add config");

    let env_vars = repo.test_env_vars();
    let (output, exit_code) =
        exec_wt_in_pty(&repo, &["config", "approvals", "add"], &env_vars, "y\n");

    assert_eq!(exit_code, 0, "add should exit cleanly. Output:\n{output}");
    assert!(
        output.contains("Commands approved"),
        "Should show approval success. Output:\n{output}"
    );
    assert!(
        output.contains("commit-template-append") && output.contains("Use conventional commits"),
        "add should list the project commit append. Output:\n{output}"
    );
}

/// `wt config approvals add` declines the prompt — covers the declined branch
/// of `add_approvals` after `approve_command_batch` returns Ok(false).
#[rstest]
fn test_config_approvals_add_decline(repo: TestRepo) {
    repo.run_git(&["remote", "remove", "origin"]);
    repo.write_project_config(r#"pre-start = "echo 'test command'""#);
    repo.commit("Add config");

    let env_vars = repo.test_env_vars();
    let (output, exit_code) =
        exec_wt_in_pty(&repo, &["config", "approvals", "add"], &env_vars, "n\n");

    assert_eq!(
        exit_code, 0,
        "decline should exit cleanly. Output:\n{output}"
    );
    assert!(
        output.contains("Commands declined"),
        "Should show decline message. Output:\n{output}"
    );
}

/// The statusline that `install-statusline` replaces is shown above its prompt,
/// and declining keeps it.
#[rstest]
fn test_install_statusline_prompt_shows_the_one_it_replaces(repo: TestRepo) {
    let claude_dir = repo.home_path().join("claude-config");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let settings_path = claude_dir.join("settings.json");
    let existing = r#"{"statusLine":{"type":"command","command":"mine"}}"#;
    std::fs::write(&settings_path, existing).unwrap();
    let mut env_vars = repo.test_env_vars();
    env_vars.push((
        "CLAUDE_CONFIG_DIR".to_string(),
        claude_dir.to_str().unwrap().to_string(),
    ));

    let (output, exit_code) = exec_wt_in_pty(
        &repo,
        &["config", "plugins", "claude", "install-statusline"],
        &env_vars,
        "n\n",
    );

    assert_eq!(exit_code, 0, "{output}");
    approval_pty_settings(&repo).bind(|| {
        assert_snapshot!(output.ansi_strip(), @r#"
        ▲ This replaces the existing statusline:
          {
            "type": "command",
            "command": "mine"
          }

        ❯ Configure statusline for Claude Code? [y/N/?] n
        "#);
    });
    assert_eq!(std::fs::read_to_string(&settings_path).unwrap(), existing);
}
