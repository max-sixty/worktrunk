//! Post-start command shell integration tests.
#![cfg(all(unix, feature = "shell-integration-tests"))]

use crate::common::{
    TestRepo, repo, resolve_git_common_dir,
    shell::{execute_shell_script, generate_init_code, path_export_syntax, wt_bin_dir},
    wait_for_file_content,
};
use rstest::rstest;
use std::fs;

/// File the test script creates in the new worktree once `wt` has returned.
const RELEASE_FLAG: &str = "released.flag";

/// A post-start command that touches `<name>.started`, waits up to 30s for
/// [`RELEASE_FLAG`] and for each `<peer>.started`, then writes `released` to
/// `<name>.txt`, or `timed-out` if any of them never appeared.
///
/// The script creates the flag only after `wt` returns, so a `wt` that waited
/// for its background hooks leaves `timed-out` behind; so does a peer that
/// never ran at the same time.
fn gated_hook(name: &str, peers: &[&str]) -> String {
    let mut files = vec![RELEASE_FLAG.to_string()];
    files.extend(peers.iter().map(|peer| format!("{peer}.started")));
    let ready = files
        .iter()
        .map(|file| format!("[ -f {file} ]"))
        .collect::<Vec<_>>()
        .join(" && ");
    format!(
        "touch {name}.started; i=0; until {ready} || [ $i -ge 300 ]; do sleep 0.1; i=$((i+1)); done; if {ready}; then echo released; else echo timed-out; fi > {name}.txt"
    )
}

/// Wait for a [`gated_hook`]'s output and check it was released.
fn assert_released(worktree: &std::path::Path, name: &str) {
    let marker = worktree.join(format!("{name}.txt"));
    wait_for_file_content(&marker);
    assert_eq!(
        fs::read_to_string(&marker).unwrap().trim(),
        "released",
        "post-start hook `{name}` timed out: wt waited for it, or its peers didn't run alongside it"
    );
}

#[rstest]
// Test with bash and fish
#[case("bash")]
#[case("fish")]
fn test_shell_integration_post_start_background(#[case] shell: &str, repo: TestRepo) {
    // Create project config with background command
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    let hook = gated_hook("bg_marker", &[]);
    fs::write(
        config_dir.join("wt.toml"),
        format!("post-start = \"{hook}\"\n"),
    )
    .unwrap();

    repo.commit("Add post-start config");

    // Pre-approve the command
    repo.write_test_approvals(&format!(
        "[projects.\"../origin\"]\napproved-commands = [\"{hook}\"]\n"
    ));

    let init_code = generate_init_code(&repo, shell);
    let bin_path = wt_bin_dir();

    let script = format!(
        r#"
        {}
        {}
        wt switch --create bg-feature
        echo "Switched to worktree"
        pwd
        touch {}
        "#,
        path_export_syntax(shell, &bin_path),
        init_code,
        RELEASE_FLAG
    );

    let output = execute_shell_script(&repo, shell, &script);

    // Verify that:
    // 1. The switch command completed (shell returned)
    // 2. We're in the new worktree
    assert!(
        output.contains("Switched to worktree") && output.contains("bg-feature"),
        "Expected to see switch completion and be in bg-feature worktree, got: {}",
        output
    );

    // Verify background command actually ran
    let worktree_path = repo.root_path().parent().unwrap().join("repo.bg-feature");

    // First check if log file was created (proves process was spawned)
    // Logs are centralized in the common git directory
    let git_common_dir = resolve_git_common_dir(&worktree_path);
    let log_dir = git_common_dir.join("wt/logs");
    assert!(
        log_dir.exists(),
        "Log directory should exist at {}",
        log_dir.display()
    );

    // Check for log files
    let log_files: Vec<_> = fs::read_dir(&log_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();

    assert!(
        !log_files.is_empty(),
        "Should have log files in {}, found: {:?}",
        log_dir.display(),
        log_files
    );

    // The hook was still waiting when the shell got control back.
    assert_released(&worktree_path, "bg_marker");
}

#[rstest]
fn test_bash_shell_integration_post_start_parallel(repo: TestRepo) {
    // Each task waits for the other to start, so they only finish released
    // when they run at the same time.
    let task1 = gated_hook("task1", &["task2"]);
    let task2 = gated_hook("task2", &["task1"]);
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        format!("[post-start]\ntask1 = \"{task1}\"\ntask2 = \"{task2}\"\n"),
    )
    .unwrap();

    repo.commit("Add multiple post-start commands");

    // Pre-approve commands
    repo.write_test_approvals(&format!(
        "[projects.\"../origin\"]\napproved-commands = [\"{task1}\", \"{task2}\"]\n"
    ));

    let init_code = generate_init_code(&repo, "bash");
    let bin_path = wt_bin_dir();

    let script = format!(
        r#"
        export PATH="{}:$PATH"
        {}
        wt switch --create parallel-test
        echo "Returned from wt"
        touch {}
        "#,
        bin_path, init_code, RELEASE_FLAG
    );

    let output = execute_shell_script(&repo, "bash", &script);
    assert!(
        output.contains("Returned from wt"),
        "Expected wt to return, got: {}",
        output
    );

    let worktree_path = repo
        .root_path()
        .parent()
        .unwrap()
        .join("repo.parallel-test");
    assert_released(&worktree_path, "task1");
    assert_released(&worktree_path, "task2");
}

#[rstest]
fn test_bash_shell_integration_post_start_blocks(repo: TestRepo) {
    // Create project config with blocking command
    let config_dir = repo.root_path().join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("wt.toml"),
        r#"pre-start = "echo 'Setup done' > setup.txt""#,
    )
    .unwrap();

    repo.commit("Add pre-start command");

    // Pre-approve command
    repo.write_test_approvals(
        r#"[projects."../origin"]
approved-commands = ["echo 'Setup done' > setup.txt"]
"#,
    );

    let init_code = generate_init_code(&repo, "bash");
    let bin_path = wt_bin_dir();

    let worktree_path = repo
        .root_path()
        .parent()
        .unwrap()
        .join("repo.blocking-test");
    let script = format!(
        r#"
        export PATH="{}:$PATH"
        {}
        wt switch --create blocking-test
        pwd
        "#,
        bin_path, init_code
    );

    let output = execute_shell_script(&repo, "bash", &script);

    // Verify we switched to the worktree
    assert!(
        output.contains("blocking-test"),
        "Expected to be in blocking-test worktree, got: {}",
        output
    );

    // Verify that pre-start command completed before wt returned (blocking behavior)
    // The file should exist immediately after wt exits
    let setup_file = worktree_path.join("setup.txt");
    assert!(
        setup_file.exists(),
        "Setup file should exist immediately after wt returns (pre-start is blocking)"
    );

    let content = fs::read_to_string(&setup_file).unwrap();
    assert!(
        content.contains("Setup done"),
        "Expected setup output, got: {}",
        content
    );
}
