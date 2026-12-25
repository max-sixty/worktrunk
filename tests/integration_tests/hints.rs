//! Hints and warnings that must match what the command would do next.

use std::fs;

use ansi_str::AnsiStr;
use rstest::rstest;
use worktrunk::testing::prepend_path;

use crate::common::{TestRepo, repo, wt_bin};

fn wt(repo: &TestRepo, args: &[&str]) -> (Option<i32>, String) {
    let output = repo.wt_command().args(args).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    (output.status.code(), stderr.ansi_strip().into_owned())
}

/// The retry a failed `pre-start` suggests runs the hook that failed, although
/// the config that declares it isn't committed, and so isn't in the new
/// worktree.
#[rstest]
#[case::command("test -e ready", Some(4))]
#[case::template("test -e ready {{ missing_var }}", Some(2))]
fn test_pre_start_retry_runs_uncommitted_hook(
    repo: TestRepo,
    #[case] hook: &str,
    #[case] status: Option<i32>,
) {
    // Passes the up-front check, which can't tell that the switch names no PR.
    let hook = hook.replace("missing_var", "pr_number");
    repo.write_project_config(&format!("pre-start = \"{hook}\"\n"));
    let (code, stderr) = wt(&repo, &["switch", "--create", "feature", "--yes"]);
    assert_eq!(code, status, "{stderr}");
    let (_, retry) = stderr.split_once("↳ To retry setup, run ").expect(&stderr);

    // Mend the cause, then paste the command.
    repo.write_project_config("pre-start = \"test -e ready\"\n");
    let feature = repo.root_path().parent().unwrap().join("repo.feature");
    fs::write(feature.join("ready"), "").unwrap();
    let mut shell = std::process::Command::new("sh");
    repo.configure_wt_cmd(&mut shell);
    prepend_path(&mut shell, wt_bin().parent().unwrap());
    let output = shell
        .args(["-c", &format!("{} --yes", retry.trim())])
        .current_dir(repo.root_path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("Running pre-start"), "{stderr}");
}

/// The global options `wt hook <type> --help` lists work after the type.
#[rstest]
fn test_hook_accepts_globals_after_type(repo: TestRepo) {
    repo.write_test_config("[pre-merge]\ntest = \"echo ran {{ args }}\"\n");
    let elsewhere = repo.root_path().parent().unwrap().to_path_buf();
    let run = |args: &[&str]| {
        let mut cmd = repo.wt_command();
        cmd.current_dir(&elsewhere).args(["hook", "pre-merge"]);
        let output = cmd.args(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr)
            .ansi_strip()
            .into_owned();
        assert!(output.status.success(), "{args:?}: {stderr}");
        stderr
    };
    let root = repo.root_path().to_str().unwrap();

    let stderr = run(&["-v", "test", "-C", root]);
    assert!(stderr.contains("pre-merge template variables:"), "{stderr}");
    let stderr = run(&["-C", root, "--config-set", "pre-merge.more = \"echo more\""]);
    assert!(stderr.contains("Running pre-merge user:more"), "{stderr}");
    let stderr = run(&[&format!("-C{root}"), "-vy", "test"]);
    assert!(stderr.contains("pre-merge template variables:"), "{stderr}");
    // After `--` they belong to the hook.
    let stderr = run(&["-C", root, "--", "-v", "-C"]);
    assert!(stderr.contains("echo ran -v -C"), "{stderr}");
    assert!(!stderr.contains("template variables:"), "{stderr}");

    // One without its value doesn't take the hook type for it.
    for option in ["-C", "--config", "--config-set"] {
        let (code, stderr) = wt(&repo, &["hook", "pre-merge", option]);
        assert_eq!(code, Some(1), "{stderr}");
        assert!(
            stderr.contains(&format!("unknown flag `{option}`")),
            "{stderr}"
        );
    }
}

/// A branch still to be created can't be switched to in the worktree that
/// occupies its path.
#[rstest]
fn test_create_at_occupied_path_suggests_another(repo: TestRepo) {
    let (code, stderr) = wt(&repo, &["switch", "--create", "feature/auth"]);
    assert_eq!(code, Some(0), "{stderr}");
    let (code, stderr) = wt(&repo, &["switch", "--create", "feature-auth"]);
    assert_eq!(code, Some(6), "{stderr}");
    insta::assert_snapshot!(stderr, @"
    ✗ Cannot switch to feature-auth — there's a worktree at the expected path _REPO_.feature-auth on branch feature/auth
    ↳ To place the worktree elsewhere, choose a different --path
    ");
}

/// A deprecated section beside its replacement isn't an unknown field: it was
/// read until the replacement appeared.
#[rstest]
fn test_superseded_section_names_its_replacement(repo: TestRepo) {
    repo.write_test_config(
        "[commit-generation]\ncommand = \"llm\"\n\n[commit.generation]\ntemplate-append = \"x\"\n",
    );
    let (_, stderr) = wt(&repo, &["config", "state", "default-branch"]);
    insta::assert_snapshot!(stderr, @"▲ User config has deprecated section [commit-generation] as well as [commit.generation], which replaces it (the deprecated section will be ignored)");
    let output = repo.wt_command().args(["config", "show"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout)
        .ansi_strip()
        .into_owned();
    assert!(
        stdout.contains(
            "▲ Deprecated section [commit-generation] will be ignored; [commit.generation] replaces it"
        ),
        "{stdout}"
    );

    // One that can't be read at all is still unknown.
    repo.write_test_config("commit-generation = \"llm\"\n");
    let (_, stderr) = wt(&repo, &["config", "state", "default-branch"]);
    assert!(
        stderr.contains("unknown field commit-generation"),
        "{stderr}"
    );
}

#[rstest]
fn test_config_set_unknown_key_warns(repo: TestRepo) {
    let (code, stderr) = wt(
        &repo,
        &[
            "--config-set",
            "list.nope=true",
            "--config-set",
            "list.branches=true",
            "config",
            "state",
            "default-branch",
        ],
    );
    assert_eq!(code, Some(0), "{stderr}");
    insta::assert_snapshot!(stderr, @"▲ --config-set has unknown field list.nope (will be ignored)");
}
