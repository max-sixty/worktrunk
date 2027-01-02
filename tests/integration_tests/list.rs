use crate::common::{
    DAY, HOUR, MINUTE, TestRepo, list_snapshots, make_snapshot_cmd, repo, repo_with_remote,
    setup_snapshot_settings_for_paths, wt_command,
};
use insta_cmd::assert_cmd_snapshot;
use rstest::rstest;

/// Creates worktrees with specific timestamps for ordering tests.
/// Returns the path to feature-current (the worktree to run tests from).
///
/// Expected order: main (^), feature-current (@), then by timestamp descending:
/// feature-newest (03:00), feature-middle (02:00), feature-oldest (00:30)
fn setup_timestamped_worktrees(repo: &mut TestRepo) -> std::path::PathBuf {
    // Create main with earliest timestamp (00:00)
    repo.commit("Initial commit on main");

    // Helper to create a commit with a specific timestamp
    fn commit_at_time(
        repo: &TestRepo,
        path: &std::path::Path,
        filename: &str,
        time: &str,
        time_short: &str,
    ) {
        let file_path = path.join(filename);
        std::fs::write(
            &file_path,
            format!("{} content", filename.trim_end_matches(".txt")),
        )
        .unwrap();

        repo.git_command()
            .env("GIT_AUTHOR_DATE", time)
            .env("GIT_COMMITTER_DATE", time)
            .args(["add", "."])
            .current_dir(path)
            .run()
            .unwrap();

        repo.git_command()
            .env("GIT_AUTHOR_DATE", time)
            .env("GIT_COMMITTER_DATE", time)
            .args(["commit", "-m", &format!("Commit at {}", time_short)])
            .current_dir(path)
            .run()
            .unwrap();
    }

    // 1. Create feature-current (01:00) - we'll run test from here
    let current_path = repo.add_worktree("feature-current");
    commit_at_time(
        repo,
        &current_path,
        "current.txt",
        "2025-01-01T01:00:00Z",
        "01:00",
    );

    // 2. Create feature-newest (03:00) - most recent, should be 3rd
    let newest_path = repo.add_worktree("feature-newest");
    commit_at_time(
        repo,
        &newest_path,
        "newest.txt",
        "2025-01-01T03:00:00Z",
        "03:00",
    );

    // 3. Create feature-middle (02:00) - should be 4th
    let middle_path = repo.add_worktree("feature-middle");
    commit_at_time(
        repo,
        &middle_path,
        "middle.txt",
        "2025-01-01T02:00:00Z",
        "02:00",
    );

    // 4. Create feature-oldest (00:30) - should be 5th
    let oldest_path = repo.add_worktree("feature-oldest");
    commit_at_time(
        repo,
        &oldest_path,
        "oldest.txt",
        "2025-01-01T00:30:00Z",
        "00:30",
    );

    current_path
}

#[rstest]
fn test_list_multiple_worktrees(repo: TestRepo) {
    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

/// `wt list` starts each worktree's fsmonitor daemon with that worktree as
/// cwd, so the start must not forward an inherited `GIT_DIR`. A `!wt` alias
/// from linked worktree `l1` exports `GIT_DIR` as `l1`'s private gitdir. A
/// daemon started for `l2` with that `GIT_DIR` binds `l1`'s socket while
/// watching `l2`, so `git status` in `l1` can miss `l1`'s edits.
///
/// A `git` shim on `PATH` records the `GIT_DIR` each `fsmonitor--daemon
/// start` receives and exits without starting a daemon. The shim enables
/// `core.fsmonitor` only on the `git config --list` call wt reads it from.
/// Setting it in the repo's config would make each `git status` start a real
/// daemon itself, through git's exec path rather than the shim.
#[rstest]
#[cfg(target_os = "macos")]
fn test_list_fsmonitor_start_drops_inherited_git_dir(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let l1 = repo.add_worktree("l1");
    let l2 = repo.add_worktree("l2");
    let l1_git_dir = std::fs::read_to_string(l1.join(".git")).unwrap();
    let l1_git_dir = l1_git_dir.trim().strip_prefix("gitdir: ").unwrap();

    let scratch = crate::common::test_tempdir();
    let markers = scratch.path().join("markers");
    std::fs::create_dir(&markers).unwrap();
    let bin_dir = scratch.path().join("bin");
    std::fs::create_dir(&bin_dir).unwrap();
    let shim = bin_dir.join("git");
    std::fs::write(
        &shim,
        format!(
            r#"#!/bin/sh
case "$1 $2" in
  'fsmonitor--daemon start')
    printf '%s' "$GIT_DIR" > {markers}/"$(basename "$(pwd)")"
    exit 0 ;;
  'config --list')
    exec {real_git} -c core.fsmonitor=true "$@" ;;
esac
exec {real_git} "$@"
"#,
            markers = shell_escape::unix::escape(markers.to_string_lossy()),
            real_git = shell_escape::unix::escape(which::which("git").unwrap().to_string_lossy()),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cmd = repo.wt_command();
    crate::common::prepend_path(&mut cmd, &bin_dir);
    let output = cmd
        .current_dir(&l1)
        .arg("list")
        .env("GIT_DIR", l1_git_dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    for worktree in [repo.root_path(), l1.as_path(), l2.as_path()] {
        let marker = markers.join(worktree.file_name().unwrap());
        let seen = std::fs::read_to_string(&marker).unwrap_or_else(|e| {
            panic!(
                "no fsmonitor daemon start ran in {}: {e}",
                worktree.display()
            )
        });
        assert_eq!(
            seen,
            "",
            "fsmonitor daemon start in {} inherited GIT_DIR",
            worktree.display()
        );
    }
}

/// The previous worktree (the target of `wt switch -`) renders like any other
/// worktree in the table and is flagged `previous` in JSON.
///
/// Simulates realistic usage by running switch commands from the correct worktree directories.
#[rstest]
fn test_list_previous_worktree_gutter(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    let switch = |branch: &str, cwd: &std::path::Path| {
        let output = repo
            .wt_command()
            .args(["switch", branch])
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "wt switch {branch} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    // From main, switch to feature (history: current=feature, previous=main)
    switch("feature", repo.root_path());
    // From feature, switch back to main (history: current=main, previous=feature)
    switch("main", &feature_path);

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let previous: Vec<&str> = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["worktree"]["previous"] == true)
        .map(|item| item["branch"].as_str().unwrap())
        .collect();
    assert_eq!(previous, ["feature"]);

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

#[rstest]
fn test_list_detached_head(repo: TestRepo) {
    repo.detach_head();

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

#[rstest]
fn test_list_detached_head_in_worktree(mut repo: TestRepo) {
    // Non-main worktree in detached HEAD SHOULD show path mismatch flag
    // (detached HEAD = "not at home", not on any branch)

    repo.add_worktree("feature");
    repo.detach_head_in_worktree("feature");

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

/// One commit, one rendering. The table's Commit cell and a detached row's
/// Branch cell both print git's `%h`, so they follow `core.abbrev` and agree
/// with the `short_sha` that `--format=json` carries. Sliced to a fixed width
/// instead, the table disagreed with its own JSON about the same commit and
/// ignored the setting entirely.
#[rstest]
fn test_list_abbreviated_sha_follows_git(mut repo: TestRepo) {
    use ansi_str::AnsiStr;

    repo.write_test_config("[list]\njson-schema = 1\n");
    repo.add_worktree("feature");
    repo.detach_head_in_worktree("feature");

    let run = |args: &[&str]| {
        let output = repo
            .wt_command()
            .args(args)
            .current_dir(repo.root_path())
            .output()
            .unwrap();
        assert!(output.status.success(), "wt {args:?} should succeed");
        output.stdout
    };

    // Git's default first, then a width nothing but `core.abbrev` explains —
    // one anchor plus one single-factor neighbor.
    for abbrev in [None, Some("12")] {
        if let Some(value) = abbrev {
            repo.run_git(&["config", "core.abbrev", value]);
        }

        let json: Vec<serde_json::Value> =
            serde_json::from_slice(&run(&["list", "--format=json"])).unwrap();
        let table = String::from_utf8_lossy(&run(&["list"]))
            .ansi_strip()
            .into_owned();

        assert!(
            json.iter().any(|item| item["branch"].is_null()),
            "the detached worktree should be listed: {json:?}"
        );
        for item in &json {
            let sha = item["commit"]["sha"].as_str().expect("full sha");
            let short = item["commit"]["short_sha"].as_str().expect("short sha");

            assert!(
                table.contains(short),
                "table should print the {short:?} that JSON reports \
                 (core.abbrev={abbrev:?}):\n{table}"
            );
            // `contains` alone passes on a longer prefix — precisely the fixed
            // 8-character slice this replaced — so rule that out as well.
            assert!(
                !table.contains(&sha[..short.len() + 1]),
                "table should stop abbreviating where git does \
                 (core.abbrev={abbrev:?}):\n{table}"
            );

            if item["branch"].is_null() {
                assert!(
                    table.lines().any(|line| line.matches(short).count() == 2),
                    "a detached row has no branch name, so one line carries {short:?} \
                     in both Branch and Commit (core.abbrev={abbrev:?}):\n{table}"
                );
            }
        }
    }
}

/// Adds a second worktree on `branch` via `git worktree add --force`, which
/// bypasses git's "already used by worktree" guard. Worktrunk never creates
/// this state itself.
fn force_duplicate_worktree(repo: &TestRepo, branch: &str) -> std::path::PathBuf {
    let dup_path = repo
        .root_path()
        .parent()
        .unwrap()
        .join(format!("repo.{branch}-dup"));
    repo.run_git(&[
        "worktree",
        "add",
        "--force",
        dup_path.to_str().unwrap(),
        branch,
    ]);
    dup_path
}

/// A branch checked out in two worktrees flags both rows with `⚐`, the same
/// irregular-mapping flag an off-template path earns, and the Path column
/// earns its place: the branch name no longer identifies the row. Before
/// this, only the off-template duplicate was flagged, and the worktree `wt`
/// actually resolves to showed nothing.
#[rstest]
fn test_list_duplicate_branch(mut repo: TestRepo) {
    repo.add_worktree("feature");
    force_duplicate_worktree(&repo, "feature");

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

/// Both JSON schemas report the duplicate: schema 1 through the single
/// `worktree.state` value, schema 2 through its own orthogonal flag.
#[rstest]
fn test_list_duplicate_branch_json(mut repo: TestRepo) {
    repo.add_worktree("feature");
    force_duplicate_worktree(&repo, "feature");

    repo.write_test_config("[list]\njson-schema = 1\n");
    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let items: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let flagged: Vec<_> = items
        .iter()
        .filter(|item| item["worktree"]["state"] == "duplicate_branch")
        .collect();
    assert_eq!(flagged.len(), 2, "both rows carry the state: {items:#?}");
    assert!(
        flagged.iter().all(|item| item["branch"] == "feature"),
        "only the duplicated branch is flagged: {items:#?}"
    );

    repo.write_test_config("[list]\njson-schema = 2\n");
    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["items"].as_array().unwrap();
    let flagged: Vec<_> = items
        .iter()
        .filter(|item| item["worktree"]["duplicate_branch"] == true)
        .collect();
    assert_eq!(flagged.len(), 2, "both rows carry the flag: {items:#?}");
    assert!(
        items
            .iter()
            .filter(|item| item["branch"] == "main")
            .all(|item| item["worktree"]["duplicate_branch"] == false),
        "the unduplicated branch stays clear: {items:#?}"
    );
}

#[rstest]
fn test_list_locked_worktree(mut repo: TestRepo) {
    repo.add_worktree("locked-feature");
    repo.lock_worktree("locked-feature", Some("Testing lock functionality"));

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

#[rstest]
fn test_list_locked_no_reason(mut repo: TestRepo) {
    repo.add_worktree("locked-no-reason");
    repo.lock_worktree("locked-no-reason", None);

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

#[rstest]
fn test_list_long_commit_message(mut repo: TestRepo) {
    // Create commit with very long message
    repo.commit("This is a very long commit message that should test how the message column handles truncation and word boundary detection in the list output");

    repo.add_worktree("feature-a");
    repo.commit("Short message");

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

#[test]
fn test_list_rotates_status_explanations() {
    let repo = TestRepo::with_initial_commit();
    std::fs::write(repo.root_path().join("untracked"), "content\n").unwrap();
    repo.write_test_config("[list]\ncolumns = [\"branch\", \"status\"]\n");
    let cache = repo
        .root_path()
        .join(".git/wt/cache/status-explanations/shown.json");
    let run = |args: &[&str], columns: &str| {
        let output = repo
            .wt_command()
            .args(args)
            .env("COLUMNS", columns)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        output
    };
    let footer = |width: &str| {
        let stderr = String::from_utf8(run(&["list"], width).stderr).unwrap();
        let (_, footer) = stderr.split_once("○ Showing").unwrap();
        footer.trim_end().to_owned()
    };

    let summary = " 1 worktree, 1 with changes";
    let first = format!("{summary}  (? untracked files)");
    let second = format!("{summary}  (^ primary worktree)");
    assert_eq!(footer("58"), first);
    let cache_after_first = std::fs::read(&cache).unwrap();
    assert_eq!(footer("36"), summary);
    let wrapped = footer("30");
    assert!(wrapped.contains('\n'), "{wrapped:?}");
    assert!(!wrapped.contains('('), "{wrapped:?}");
    run(&["list", "--format=json"], "58");
    run(&["list", "statusline"], "58");
    assert_eq!(std::fs::read(&cache).unwrap(), cache_after_first);
    assert_eq!(footer("58"), second);
    assert_eq!(footer("58"), first);

    for args in [
        &["config", "state", "get", "--format=json"][..],
        &["config", "state", "cache", "get", "--format=json"][..],
    ] {
        let state: serde_json::Value = serde_json::from_slice(&run(args, "58").stdout).unwrap();
        assert_eq!(
            state["status_explanations"],
            serde_json::json!(["? untracked files"])
        );
    }
    let state = run(&["config", "state", "cache", "get"], "58");
    assert!(String::from_utf8_lossy(&state.stdout).contains("1 explanation shown"));
    run(&["config", "state", "cache", "clear"], "58");
    assert!(!cache.exists());
    assert_eq!(footer("58"), first);

    std::fs::write(&cache, b"{truncated").unwrap();
    assert_eq!(footer("58"), first);
    std::fs::remove_file(&cache).unwrap();
    std::fs::create_dir(&cache).unwrap();
    assert_eq!(footer("58"), first);
    assert!(cache.is_dir());
}

#[rstest]
fn test_list_escapes_commit_controls(repo: TestRepo) {
    let subject = "hello\x1b]52;c;YQ==\x07 café";
    repo.commit(subject);
    let output = repo
        .wt_command()
        .args(["list", "--format=table"])
        .env("CLICOLOR_FORCE", "1")
        .env("COLUMNS", "200")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains(r"hello\u{1b}]52;c;YQ==\u{7} café"),
        "{stdout:?}"
    );
    assert!(!stdout.contains("\x1b]52;"), "{stdout:?}");
    assert!(stdout.contains("\x1b["), "test must exercise styled output");

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["items"][0]["head"]["subject"], subject);
}

#[rstest]
fn test_list_unicode_commit_message(mut repo: TestRepo) {
    // Create commit with Unicode message
    repo.commit("Add support for 日本語 and émoji 🎉");

    repo.add_worktree("feature-test");
    repo.commit("Fix bug with café ☕ handling");

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

#[rstest]
fn test_list_many_worktrees_with_varied_stats(mut repo: TestRepo) {
    // Create multiple worktrees with different characteristics
    repo.add_worktree("short");

    repo.add_worktree("medium-name");

    repo.add_worktree("very-long-branch-name-here");

    repo.add_worktree("with-changes");

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

// Removed: test_list_json_single_worktree and test_list_json_multiple_worktrees
// Basic JSON serialization is covered by test_list_json_with_metadata

#[rstest]
fn test_list_json_with_metadata(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");

    // Create a plain worktree (on its branch, despite the name)
    repo.add_worktree("feature-detached");

    // Create locked worktree
    repo.add_worktree("locked-feature");
    repo.lock_worktree("locked-feature", Some("Testing"));

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--format=json");
        cmd
    });
}

/// Schema 2 is the default: an envelope with repo facts and per-item
/// orthogonal facts. Pins the full shape, including the absence rule (locked
/// reason present, integration null vs absent).
#[rstest]
fn test_list_json_schema_2_envelope(mut repo: TestRepo) {
    repo.add_worktree("feature-detached");
    repo.add_worktree("locked-feature");
    repo.lock_worktree("locked-feature", Some("Testing"));

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--format=json");
        cmd
    });
}

/// `--minimal` lists the same rows, in the same order and with the same
/// identity, as an ordinary listing, and omits everything the skipped tasks
/// would have produced. Inherited config that would otherwise fetch CI and
/// generate summaries doesn't bring them back.
#[rstest]
fn test_list_json_minimal_keeps_identity(mut repo: TestRepo) {
    repo.add_worktree("feature");
    let detached = repo.add_worktree("detached");
    repo.git_command()
        .current_dir(&detached)
        .args(["switch", "--detach"])
        .run()
        .unwrap();
    repo.add_worktree("locked");
    repo.lock_worktree("locked", Some("Testing"));
    std::fs::write(repo.root_path().join("dirty.txt"), "dirty").unwrap();

    let list = |extra: &[&str]| {
        let output = repo
            .wt_command()
            .args(["list", "--format=json", "--branches"])
            .args(extra)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let skipped = [
        "default_branch",
        "upstream",
        "marker",
        "pr",
        "checks",
        "summary",
    ];
    let skipped_worktree = ["modified_at", "operation", "changes"];
    let identity = |envelope: &serde_json::Value| -> Vec<serde_json::Value> {
        envelope["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                let mut item = item.clone();
                let object = item.as_object_mut().unwrap();
                object.remove("display");
                for key in skipped {
                    object.remove(key);
                }
                if let Some(worktree) = object.get_mut("worktree") {
                    for key in skipped_worktree {
                        worktree.as_object_mut().unwrap().remove(key);
                    }
                }
                item
            })
            .collect()
    };

    let ordinary = list(&[]);
    repo.write_test_config(
        r#"
[list]
full = true
summary = true

[commit.generation]
command = "echo unused"
"#,
    );
    let minimal = list(&["--minimal"]);

    assert_eq!(
        minimal["collected"],
        serde_json::json!({"minimal": true, "ci": false, "summary": false})
    );
    assert_eq!(identity(&minimal), identity(&ordinary));
    let items = minimal["items"].as_array().unwrap();
    assert!(items.iter().any(|item| item["branch"].is_null()));
    for item in items {
        for key in skipped {
            assert!(item.get(key).is_none(), "{key} in {item}");
        }
        if let Some(worktree) = item.get("worktree") {
            for key in skipped_worktree {
                assert!(worktree.get(key).is_none(), "{key} in {item}");
            }
        }
    }
}

#[rstest]
fn test_list_minimal_table(mut repo: TestRepo) {
    repo.add_worktree("feature");

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--minimal");
        cmd
    });
}

#[rstest]
fn test_list_batches_shared_comparisons_once(repo: TestRepo) {
    use worktrunk::trace::{TraceEntryKind, parse_lines};

    let main = repo.git_output(&["rev-parse", "main"]);
    for n in 0..9 {
        let name = format!("topic{n}");
        let tip = repo.git_output(&["commit-tree", "main^{tree}", "-p", "main", "-m", &name]);
        repo.run_git(&["update-ref", &format!("refs/heads/{name}"), &tip]);
        repo.run_git(&["branch", "--set-upstream-to=main", &name]);
    }
    let output = repo
        .wt_command()
        .args(["-vv", "list", "--branches", "--format=json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let trace = std::fs::read_to_string(repo.root_path().join(".git/wt/logs/trace.jsonl")).unwrap();
    let walks: Vec<_> = parse_lines(&trace)
        .into_iter()
        .filter_map(|entry| match entry.kind {
            TraceEntryKind::Command { command, .. } if command.contains("%(ahead-behind:") => {
                Some(command)
            }
            _ => None,
        })
        .collect();
    assert_eq!(walks.len(), 1, "{walks:?}");
    assert!(walks[0].contains(&main));
}

/// `--minimal` runs none of the per-worktree probes, nor the post-skeleton
/// ref snapshot and priming that only those probes consume.
#[rstest]
fn test_list_minimal_skips_probes(mut repo: TestRepo) {
    use worktrunk::trace::{TraceEntryKind, emit::DIAGNOSTIC_CONTEXT, parse_lines};

    repo.add_worktree("feature");
    let commands = |extra: &[&str]| -> Vec<String> {
        let output = repo
            .wt_command()
            .args(["-vv", "list", "--format=json"])
            .args(extra)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let trace = std::fs::read_to_string(repo.root_path().join(".git/wt/logs/trace.jsonl"))
            .expect("-vv should write trace.jsonl");
        parse_lines(&trace)
            .into_iter()
            .filter(|entry| entry.context.as_deref() != Some(DIAGNOSTIC_CONTEXT))
            .filter_map(|entry| match entry.kind {
                TraceEntryKind::Command { command, .. } => Some(command),
                _ => None,
            })
            .collect()
    };
    let probes = |commands: &[String]| -> Vec<String> {
        commands
            .iter()
            .filter(|command| {
                command.split_whitespace().any(|arg| {
                    matches!(arg, "status" | "merge-base" | "rev-list" | "merge-tree")
                        || arg.starts_with("diff-")
                        || arg.starts_with("fsmonitor")
                        || arg == "refs/remotes/"
                })
            })
            .cloned()
            .collect()
    };

    // Control: an ordinary listing runs the probes.
    assert!(!probes(&commands(&[])).is_empty());

    let minimal = commands(&["--minimal"]);
    assert!(
        minimal
            .iter()
            .any(|command| command.contains("worktree list")),
        "{minimal:?}"
    );
    assert_eq!(probes(&minimal), Vec::<String>::new());
}

#[rstest]
fn test_list_json_modified_at(repo: TestRepo) {
    let list = || {
        let output = repo
            .wt_command()
            .args(["list", "--format=json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let clean = list();
    let row = clean["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["worktree"]["current"] == true)
        .unwrap();
    assert!(row["head"]["committed_at"].is_string());
    assert_eq!(row["worktree"]["modified_at"], row["head"]["committed_at"]);

    // A nested untracked file must contribute its own mtime, not its directory's.
    let directory = repo.root_path().join("activity");
    std::fs::create_dir(&directory).unwrap();
    // Windows rejects newlines in filenames (os error 123), so only use the
    // newline name where it can exist; the -z parsing coverage stays on Unix.
    let filename = if cfg!(target_os = "windows") {
        "new file.txt"
    } else {
        "new \nfile.txt"
    };
    let path = directory.join(filename);
    let file = std::fs::File::create(path).unwrap();
    let timestamp = worktrunk::testing::TEST_EPOCH + 86400;
    file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(timestamp))
        .unwrap();
    let dirty = list();
    let row = dirty["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["worktree"]["current"] == true)
        .unwrap();
    assert_eq!(
        row["worktree"]["modified_at"],
        worktrunk::utils::format_timestamp_iso8601_opt(timestamp as i64).unwrap()
    );
}

/// `[list] json-schema` selects the output schema: unset emits schema 2,
/// explicit schema 1 preserves the bare array, and invalid values warn before
/// falling back to schema 2.
#[rstest]
fn test_list_json_schema_selection(repo: TestRepo) {
    // Unset → schema 2 with no migration warning.
    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["schema"], 2);
    assert!(json["items"].as_array().is_some_and(|i| !i.is_empty()));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("json-schema"),
        "the default should not warn: {stderr}"
    );

    // Explicit 1 → schema 1, no warning.
    repo.write_test_config("[list]\njson-schema = 1\n");
    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!json.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("json-schema"),
        "explicit value should not warn: {stderr}"
    );

    // Explicit 2 → envelope, no warning.
    repo.write_test_config("[list]\njson-schema = 2\n");
    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["schema"], 2);
    assert_eq!(json["repo"]["default_branch"], "main");
    assert!(json["items"].as_array().is_some_and(|i| !i.is_empty()));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("json-schema"),
        "no warning with a valid value"
    );

    // Invalid value → warn and degrade to schema 2, like a config type
    // error (config problems never brick a command).
    repo.write_test_config("[list]\njson-schema = 3\n");
    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "invalid value must not fail");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["schema"], 2, "degrades to schema 2");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("expected 1 or 2"),
        "invalid value should warn: {stderr}"
    );
}

/// `repo_url` is derived locally from the primary remote, converting an SSH
/// remote to its HTTPS web URL without shelling out to a forge.
#[rstest]
fn test_list_json_repo_url_from_ssh_remote(repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");
    // A real forge SSH remote. The local-path remote the fixture configures
    // doesn't parse as a remote URL, so `repo_url` would be absent for it.
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "git@github.com:owner/repo.git",
    ]);

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "wt list should succeed");

    let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let row = json.first().expect("at least one row");
    assert_eq!(
        row["repo_url"].as_str(),
        Some("https://github.com/owner/repo"),
        "SSH remote should derive the HTTPS web URL"
    );
    assert_eq!(
        row["repo"]["url"].as_str(),
        Some("https://github.com/owner/repo")
    );
    assert_eq!(row["repo"]["provider"].as_str(), Some("github"));
    assert_eq!(row["repo"]["host"].as_str(), Some("github.com"));
    assert_eq!(row["repo"]["owner"].as_str(), Some("owner"));
    assert_eq!(row["repo"]["name"].as_str(), Some("repo"));
    assert_eq!(row["repo"]["remote"].as_str(), Some("origin"));
    assert!(
        row["repo"].get("project").is_none(),
        "GitHub repo metadata should not include project"
    );
}

/// A self-hosted instance names its forge however it likes — its own label, a
/// hyphenated one, inside a word, or a single-label SSH alias — and the
/// provider follows the name with no config. The statusline stays silent.
#[rstest]
fn test_list_json_provider_reads_branded_self_hosted_hosts(repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");
    for (remote, host, provider) in [
        (
            "https://github-enterprise.acme.com/owner/repo.git",
            "github-enterprise.acme.com",
            "github",
        ),
        (
            "https://gitlab-internal.company.com/owner/repo.git",
            "gitlab-internal.company.com",
            "gitlab",
        ),
        (
            "https://mygithub.com/owner/repo.git",
            "mygithub.com",
            "github",
        ),
        (
            "git@github-personal:owner/repo.git",
            "github-personal",
            "github",
        ),
    ] {
        repo.run_git(&["remote", "set-url", "origin", remote]);
        let output = repo
            .wt_command()
            .args(["list", "--format=json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "wt list should succeed for {remote}"
        );

        let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
        let row = json.first().expect("at least one row");
        assert_eq!(row["repo"]["provider"].as_str(), Some(provider), "{remote}");
        assert_eq!(row["repo"]["host"].as_str(), Some(host), "{remote}");
    }
}

#[rstest]
fn test_list_json_configured_azure_generic_remote_is_unknown(repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://git.example.com/owner/repo.git",
    ]);
    repo.write_project_config("[forge]\nplatform = \"azure-devops\"\n");

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "wt list should succeed");

    let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let row = json.first().expect("at least one row");
    assert_eq!(
        row["repo_url"].as_str(),
        Some("https://git.example.com/owner/repo")
    );
    assert_eq!(
        row["repo"]["url"].as_str(),
        Some("https://git.example.com/owner/repo")
    );
    assert_eq!(row["repo"]["provider"].as_str(), Some("unknown"));
    assert_eq!(row["repo"]["host"].as_str(), Some("git.example.com"));
    assert_eq!(row["repo"]["owner"].as_str(), Some("owner"));
    assert_eq!(row["repo"]["name"].as_str(), Some("repo"));
    assert_eq!(row["repo"]["remote"].as_str(), Some("origin"));
    assert!(
        row["repo"].get("project").is_none(),
        "generic repo metadata should not include an Azure project"
    );
}

/// A branch whose tree equals main's, reached through different commits,
/// is integrated by `trees_match`.
#[rstest]
fn test_list_json_tree_matches_main(mut repo: TestRepo) {
    // Create feature branch with a worktree
    repo.add_worktree_with_commit(
        "feature-merged",
        "feature.txt",
        "feature content",
        "Feature commit",
    );

    // Make an independent commit with the same content on main
    std::fs::write(repo.root_path().join("feature.txt"), "feature content").unwrap();
    repo.run_git(&["add", "."]);
    repo.run_git(&["commit", "-m", "Same content on main"]);

    // feature-merged is neither main's commit nor its ancestor, and it adds
    // feature.txt beyond the merge-base, so the cheaper integration checks
    // miss. Its tree matches main's, so JSON reports
    // integration `"reason": "trees_match"`.
    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--format=json");
        cmd
    });
}

#[rstest]
fn test_list_with_branches_flag(mut repo: TestRepo) {
    // Create some branches without worktrees
    repo.create_branch("feature-without-worktree");
    repo.create_branch("another-branch");
    repo.create_branch("fix-bug");

    // Create one branch with a worktree
    repo.add_worktree("feature-with-worktree");

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--branches");
        cmd
    });
}

#[rstest]
fn test_list_with_branches_flag_no_available(mut repo: TestRepo) {
    // All branches have worktrees (only main exists and has worktree)
    repo.add_worktree("feature-a");
    repo.add_worktree("feature-b");

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--branches");
        cmd
    });
}

#[rstest]
fn test_list_with_branches_flag_only_branches(repo: TestRepo) {
    // Create several branches without worktrees
    repo.create_branch("branch-alpha");
    repo.create_branch("branch-beta");
    repo.create_branch("branch-gamma");

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--branches");
        cmd
    });
}

#[rstest]
fn test_list_with_remotes_flag(#[from(repo_with_remote)] repo: TestRepo) {
    // Create feature branches in the main repo and push them
    repo.create_branch("remote-feature-1");
    repo.create_branch("remote-feature-2");
    repo.push_branch("remote-feature-1");
    repo.push_branch("remote-feature-2");

    // Delete the local branches - now they only exist as origin/remote-feature-*
    repo.run_git(&["branch", "-D", "remote-feature-1", "remote-feature-2"]);

    // Should show:
    // - main worktree (primary)
    // - origin/remote-feature-1 (remote branch without local worktree)
    // - origin/remote-feature-2 (remote branch without local worktree)
    // Should NOT show origin/main (main has a worktree)
    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--remotes");
        cmd
    });
}

#[rstest]
fn test_list_with_remotes_and_branches(#[from(repo_with_remote)] repo: TestRepo) {
    // Create local-only branches (not worktrees, not pushed)
    repo.create_branch("local-only-1");
    repo.create_branch("local-only-2");

    // Create branches, push them, then delete locally to make them remote-only
    repo.create_branch("remote-only-1");
    repo.create_branch("remote-only-2");
    repo.push_branch("remote-only-1");
    repo.push_branch("remote-only-2");
    repo.run_git(&["branch", "-D", "remote-only-1", "remote-only-2"]);

    // Should show:
    // - main worktree
    // - local-only-1 branch (local, no worktree)
    // - local-only-2 branch (local, no worktree)
    // - origin/remote-only-1 (remote, no local)
    // - origin/remote-only-2 (remote, no local)
    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.args(["--branches", "--remotes"]);
        cmd
    });
}

#[rstest]
fn test_list_with_remotes_filters_tracked_worktrees(#[from(repo_with_remote)] mut repo: TestRepo) {
    // Create a worktree and push with tracking
    repo.add_worktree("feature-with-worktree");
    let feature_path = repo.worktree_path("feature-with-worktree");
    repo.run_git_in(
        feature_path,
        &["push", "-u", "origin", "feature-with-worktree"],
    );

    // Create a branch, push it, delete it locally (remote-only)
    repo.create_branch("remote-only");
    repo.push_branch("remote-only");
    repo.run_git(&["branch", "-D", "remote-only"]);

    // Should show:
    // - main worktree
    // - feature-with-worktree worktree
    // - origin/remote-only (remote branch not tracked by any local branch)
    // Should NOT show origin/main or origin/feature-with-worktree (both tracked)
    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--remotes");
        cmd
    });
}

#[rstest]
fn test_list_with_remotes_filters_tracked_branches(#[from(repo_with_remote)] repo: TestRepo) {
    // Create a local branch (no worktree) and push with tracking
    repo.create_branch("tracked-branch");
    repo.run_git(&["push", "-u", "origin", "tracked-branch"]);

    // Create a branch, push it, then delete locally (remote-only)
    repo.create_branch("remote-only");
    repo.push_branch("remote-only");
    repo.run_git(&["branch", "-D", "remote-only"]);

    // Should show:
    // - main worktree
    // - origin/remote-only (remote branch not tracked by any local branch)
    // Should NOT show origin/main (tracked by main + has worktree)
    // Should NOT show origin/tracked-branch (tracked by local tracked-branch)
    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--remotes");
        cmd
    });
}

#[rstest]
fn test_list_with_remotes_and_full(#[from(repo_with_remote)] repo: TestRepo) {
    // Create remote-only branches (no local tracking)
    repo.create_branch("feature-remote");
    repo.push_branch("feature-remote");
    repo.run_git(&["branch", "-D", "feature-remote"]);

    // Set a GitHub-style URL AFTER pushing so platform detection works
    // This exercises the remote_hint path in Repository::ci_platform
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://github.com/owner/test-repo.git",
    ]);

    // Run with --full to trigger CiBranchName::from_branch_ref for remote branches
    // This exercises the is_remote=true code path even without gh/glab auth
    // (CI detection will return None, but the branch parsing is still covered)
    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.args(["--remotes", "--full"]);
        cmd
    });
}

#[rstest]
fn test_list_json_preserves_slash_named_remote(#[from(repo_with_remote)] repo: TestRepo) {
    repo.create_branch("remote-only");
    repo.push_branch("remote-only");
    repo.run_git(&["branch", "-D", "remote-only"]);
    repo.run_git(&["remote", "rename", "origin", "team/fork"]);

    // Both prefixes are configured; use the complete remote name.
    repo.run_git(&["config", "remote.team.url", "https://example.com/team.git"]);
    repo.run_git(&[
        "symbolic-ref",
        "refs/remotes/team/fork/HEAD",
        "refs/remotes/team/fork/main",
    ]);

    let output = repo
        .wt_command()
        .args(["list", "--remotes", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "wt list should succeed");

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["items"].as_array().expect("schema 2 items");
    let remote = items
        .iter()
        .find(|item| item.get("remote").is_some())
        .expect("remote-only row");
    assert_eq!(remote["branch"], "remote-only");
    assert_eq!(remote["remote"], "team/fork");

    let main = items
        .iter()
        .find(|item| item["branch"] == "main")
        .expect("main row");
    assert_eq!(main["upstream"]["remote"], "team/fork");
}

#[rstest]
fn test_list_with_orphaned_remote_ref(#[from(repo_with_remote)] repo: TestRepo) {
    // Create a remote-tracking ref for a non-existent remote.
    // This simulates a ref that remains after a remote is deleted.
    let head_sha = repo
        .git_command()
        .args(["rev-parse", "HEAD"])
        .run()
        .unwrap()
        .stdout;
    let head_sha = String::from_utf8_lossy(&head_sha);
    let head_sha = head_sha.trim();
    repo.run_git(&[
        "update-ref",
        "refs/remotes/deleted-remote/orphaned-branch",
        head_sha,
    ]);

    // Verify the ref exists but the remote doesn't
    let remotes = repo.git_command().args(["remote"]).run().unwrap().stdout;
    let remotes = String::from_utf8_lossy(&remotes);
    assert!(
        !remotes.contains("deleted-remote"),
        "deleted-remote should not exist"
    );

    // The orphaned ref should still appear — split_once('/') parses it correctly
    // even though the remote no longer exists.
    let output = repo
        .wt_command()
        .args(["list", "--remotes", "--full"])
        .output()
        .unwrap();
    assert!(output.status.success(), "command should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("deleted-remote/orphaned-branch"),
        "should show orphaned remote branch in output: {stdout}"
    );
}

/// A remote-row must resolve to `refs/remotes/<name>` even when a local branch
/// with the literal same short name exists. Git allows local branches like
/// `origin/foo`; without qualifying the ref, `git rev-parse origin/foo` picks
/// `refs/heads/origin/foo` and the remote row silently reports stats against
/// the local branch.
#[rstest]
fn test_list_remote_row_not_shadowed_by_same_named_local_branch(
    #[from(repo_with_remote)] repo: TestRepo,
) {
    repo.write_test_config("[list]\njson-schema = 1\n");

    // Remote `foo` = one commit ahead of main.
    repo.create_branch("foo");
    repo.run_git(&["checkout", "foo"]);
    std::fs::write(repo.root_path().join("remote.txt"), "remote").unwrap();
    repo.run_git(&["add", "."]);
    repo.run_git(&["commit", "-m", "Remote foo commit"]);
    repo.push_branch("foo");

    // Drop local `foo` so only `refs/remotes/origin/foo` remains.
    repo.run_git(&["checkout", "main"]);
    repo.run_git(&["branch", "-D", "foo"]);

    // Local branch literally named `origin/foo`, two commits ahead of main on a
    // different history from the remote.
    repo.run_git(&["checkout", "-b", "origin/foo"]);
    std::fs::write(repo.root_path().join("local1.txt"), "local1").unwrap();
    repo.run_git(&["add", "."]);
    repo.run_git(&["commit", "-m", "Local origin/foo 1"]);
    std::fs::write(repo.root_path().join("local2.txt"), "local2").unwrap();
    repo.run_git(&["add", "."]);
    repo.run_git(&["commit", "-m", "Local origin/foo 2"]);
    repo.run_git(&["checkout", "main"]);

    let output = repo
        .wt_command()
        .args(["list", "--remotes", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "wt list should succeed");

    let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let remote_row = json
        .iter()
        .find(|w| w["branch"] == "origin/foo" && w["kind"] == "branch")
        .expect("remote row origin/foo should be present in --remotes output");

    assert_eq!(
        remote_row["main"]["ahead"].as_u64(),
        Some(1),
        "remote row must report remote-branch ahead count (1), not local (2): {remote_row:#?}"
    );
}

#[rstest]
fn test_list_json_with_display_fields(mut repo: TestRepo) {
    repo.commit("Initial commit on main");

    // Create feature branch with commits (ahead of main)
    repo.add_worktree("feature-ahead");

    // Make commits in the feature worktree
    let feature_path = repo.worktree_path("feature-ahead");
    std::fs::write(feature_path.join("feature.txt"), "feature content").unwrap();
    repo.run_git_in(feature_path, &["add", "."]);
    repo.run_git_in(feature_path, &["commit", "-m", "Feature commit 1"]);
    repo.run_git_in(
        feature_path,
        &["commit", "--allow-empty", "-m", "Feature commit 2"],
    );

    // Add uncommitted changes to populate the working-diff column
    std::fs::write(feature_path.join("uncommitted.txt"), "uncommitted").unwrap();
    std::fs::write(feature_path.join("feature.txt"), "modified content").unwrap();

    for name in ["uncommitted.txt", "feature.txt"] {
        std::fs::OpenOptions::new()
            .write(true)
            .open(feature_path.join(name))
            .unwrap()
            .set_modified(
                std::time::UNIX_EPOCH
                    + std::time::Duration::from_secs(worktrunk::testing::TEST_EPOCH),
            )
            .unwrap();
    }

    // Create another feature that will be behind after main advances
    repo.add_worktree("feature-behind");

    // Make more commits on main (so feature-behind is behind)
    repo.commit("Main commit 1");
    repo.commit("Main commit 2");

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--format=json");
        cmd
    });
}

#[rstest]
fn test_list_ordering_rules(mut repo: TestRepo) {
    let current_path = setup_timestamped_worktrees(&mut repo);

    // Run from feature-current worktree to test "current worktree" logic
    assert_cmd_snapshot!(list_snapshots::command(&repo, &current_path));
}

#[rstest]
#[case("origin")]
#[case(".")]
fn test_list_upstream_remote_comes_from_tracking_config(
    #[from(repo_with_remote)] repo: TestRepo,
    #[case] remote: &str,
) {
    // The same short ref can mean remote origin + branch fork/main or
    // remote origin/fork + branch main. Git's tracking config decides.
    repo.run_git(&["config", "remote.origin/fork.url", "unused"]);
    repo.run_git(&["config", "branch.main.remote", remote]);
    repo.run_git(&["config", "branch.main.merge", "refs/heads/fork/main"]);
    repo.run_git(&["update-ref", "refs/remotes/origin/fork/main", "HEAD"]);
    repo.create_branch("fork/main");

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let main = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["branch"] == "main")
        .unwrap();
    if remote == "." {
        // Local tracking has no remote upstream object.
        assert!(main.get("upstream").is_none());
    } else {
        assert_eq!(main["upstream"]["remote"], "origin");
        assert_eq!(main["upstream"]["branch"], "fork/main");
    }
}

#[rstest]
fn test_list_with_upstream_tracking(mut repo: TestRepo) {
    repo.commit("Initial commit on main");

    // Set up remote - this already pushes main
    repo.setup_remote("main");

    // Scenario 1: Branch in sync with remote (should show ↑0 ↓0)
    let in_sync_wt = repo.add_worktree("in-sync");
    repo.run_git_in(&in_sync_wt, &["push", "-u", "origin", "in-sync"]);

    // Scenario 2: Branch ahead of remote (should show ↑2)
    let ahead_wt = repo.add_worktree("ahead");
    repo.run_git_in(&ahead_wt, &["push", "-u", "origin", "ahead"]);

    // Make 2 commits ahead
    std::fs::write(ahead_wt.join("ahead1.txt"), "ahead 1").unwrap();
    repo.run_git_in(&ahead_wt, &["add", "."]);
    repo.run_git_in(&ahead_wt, &["commit", "-m", "Ahead commit 1"]);

    std::fs::write(ahead_wt.join("ahead2.txt"), "ahead 2").unwrap();
    repo.run_git_in(&ahead_wt, &["add", "."]);
    repo.run_git_in(&ahead_wt, &["commit", "-m", "Ahead commit 2"]);

    // Scenario 3: Branch behind remote (should show ↓1)
    let behind_wt = repo.add_worktree("behind");
    std::fs::write(behind_wt.join("behind.txt"), "behind").unwrap();
    repo.run_git_in(&behind_wt, &["add", "."]);
    repo.run_git_in(&behind_wt, &["commit", "-m", "Behind commit"]);
    repo.run_git_in(&behind_wt, &["push", "-u", "origin", "behind"]);
    // Reset local to one commit behind
    repo.run_git_in(&behind_wt, &["reset", "--hard", "HEAD~1"]);

    // Scenario 4: Branch both ahead and behind (should show ↑1 ↓1)
    let diverged_wt = repo.add_worktree("diverged");
    std::fs::write(diverged_wt.join("diverged.txt"), "diverged").unwrap();
    repo.run_git_in(&diverged_wt, &["add", "."]);
    repo.run_git_in(&diverged_wt, &["commit", "-m", "Diverged remote commit"]);
    repo.run_git_in(&diverged_wt, &["push", "-u", "origin", "diverged"]);
    // Reset and make different commit
    repo.run_git_in(&diverged_wt, &["reset", "--hard", "HEAD~1"]);
    std::fs::write(diverged_wt.join("different.txt"), "different").unwrap();
    repo.run_git_in(&diverged_wt, &["add", "."]);
    repo.run_git_in(&diverged_wt, &["commit", "-m", "Diverged local commit"]);

    // Scenario 5: Branch without upstream (should show blank)
    let no_upstream_wt = repo.add_worktree("no-upstream");

    // Run git status to ensure the worktree is fully initialized on Windows.
    // Without this, Windows CI may show 55y (Unix epoch) because the worktree
    // isn't ready when wt list tries to read commit timestamps.
    repo.run_git_in(&no_upstream_wt, &["status", "--porcelain"]);

    // Scenario 6: Upstream configured but remote ref deleted (git's [gone] state).
    // Should be treated as no upstream — blank Remote column, no error.
    let gone_wt = repo.add_worktree("gone-upstream");
    repo.run_git_in(&gone_wt, &["push", "-u", "origin", "gone-upstream"]);
    repo.run_git(&["push", "origin", "--delete", "gone-upstream"]);
    repo.run_git_in(&gone_wt, &["fetch", "--prune", "origin"]);

    // Run list --branches --full to show all columns including Remote
    assert_cmd_snapshot!("with_upstream_tracking", {
        let mut cmd = repo.wt_command();
        cmd.args(["list", "--branches", "--full"]);
        cmd
    });
}

/// When the local default branch lags its upstream (a fork whose `main` sits
/// behind `origin/main`), the `^↕`/`^…±` columns must measure each
/// branch against the upstream tip, not the stale local tip. Otherwise every
/// branch reads as ahead by every commit the local default is missing.
#[rstest]
fn test_list_branch_stats_use_upstream_when_local_default_lags(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");

    repo.commit("c0");
    repo.setup_remote("main");
    // Persist the default branch so detection is deterministic.
    repo.run_git(&["config", "worktrunk.default-branch", "main"]);

    // Advance origin/main three commits ahead, then pin local main back so it
    // lags its upstream by three commits (the stale-fork shape).
    repo.commit("upstream 1");
    repo.commit("upstream 2");
    repo.commit("upstream 3");
    repo.run_git(&["push", "origin", "main"]);
    repo.run_git(&["reset", "--hard", "HEAD~3"]);
    repo.run_git(&["fetch", "origin"]);

    // Feature branch off the real upstream tip, two commits ahead.
    let feature_wt = repo.add_worktree("feature");
    repo.run_git_in(&feature_wt, &["reset", "--hard", "origin/main"]);
    std::fs::write(feature_wt.join("feat.txt"), "a\n").unwrap();
    repo.run_git_in(&feature_wt, &["add", "."]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "feature commit 1"]);
    std::fs::write(feature_wt.join("feat.txt"), "a\nb\n").unwrap();
    repo.run_git_in(&feature_wt, &["add", "."]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "feature commit 2"]);

    let output = repo
        .wt_command()
        .args(["list", "--branches", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "wt list should succeed");

    let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let feature = json
        .iter()
        .find(|w| w["branch"] == "feature")
        .expect("feature row should be present");

    // Two commits ahead of the upstream tip — not five (3 stale + 2 feature).
    assert_eq!(
        feature["main"]["ahead"].as_u64(),
        Some(2),
        "ahead must be measured against origin/main, not the stale local main: {feature:#?}"
    );
    assert_eq!(feature["main"]["behind"].as_u64(), Some(0));
    // The diff reflects only the feature's own additions, not the three
    // upstream commits the local default is missing.
    assert_eq!(
        feature["main"]["diff"]["added"].as_u64(),
        Some(2),
        "branch diff must be measured against origin/main: {feature:#?}"
    );
}

/// The mirror of the lagging-fork case: when the local default branch is
/// *ahead* of its upstream (local commits not yet pushed, e.g. just after a
/// local `wt merge`), the base must stay local. Otherwise a sibling branch
/// would show those unpushed default-branch commits in its own counts. This
/// pins the contract that `comparison_base` reuses `integration_targets`'
/// superset selection rather than naively preferring the upstream ref.
#[rstest]
fn test_list_branch_stats_stay_local_when_default_ahead_of_upstream(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");

    repo.commit("c0");
    repo.setup_remote("main");
    repo.run_git(&["config", "worktrunk.default-branch", "main"]);

    // Advance local main three commits past origin/main, leaving them unpushed
    // so the local default is ahead of its upstream.
    repo.commit("local main 1");
    repo.commit("local main 2");
    repo.commit("local main 3");
    repo.run_git(&["fetch", "origin"]);

    // Feature off the local default tip, two commits ahead.
    let feature_wt = repo.add_worktree("feature");
    std::fs::write(feature_wt.join("feat.txt"), "a\n").unwrap();
    repo.run_git_in(&feature_wt, &["add", "."]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "feature commit 1"]);
    std::fs::write(feature_wt.join("feat.txt"), "a\nb\n").unwrap();
    repo.run_git_in(&feature_wt, &["add", "."]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "feature commit 2"]);

    let output = repo
        .wt_command()
        .args(["list", "--branches", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "wt list should succeed");

    let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let feature = json
        .iter()
        .find(|w| w["branch"] == "feature")
        .expect("feature row should be present");

    // Two commits ahead of the LOCAL default tip — not five (which would
    // wrongly fold in the three unpushed local-main commits by measuring
    // against origin/main).
    assert_eq!(
        feature["main"]["ahead"].as_u64(),
        Some(2),
        "ahead must stay measured against local main when it leads origin/main: {feature:#?}"
    );
    assert_eq!(feature["main"]["behind"].as_u64(), Some(0));
}

#[rstest]
fn test_list_primary_on_different_branch(mut repo: TestRepo) {
    repo.switch_primary_to("develop");
    assert_eq!(repo.current_branch(), "develop");

    repo.add_worktree("feature-a");
    repo.add_worktree("feature-b");

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

/// Set up the clean worktree state shared by the user-marker documentation snapshots.
fn setup_user_marker_example(repo: &mut TestRepo) {
    repo.remove_fixture_worktrees();
    repo.commit_with_age("Initial commit", DAY);

    // Branch ahead of main with commits and user marker 🤖
    let _feature_wt = repo.add_worktree_with_commit(
        "feature-api",
        "api.rs",
        "// API implementation",
        "Add REST API endpoints",
    );
    // Set user marker
    repo.set_marker("feature-api", "🤖");

    // Branch with uncommitted changes and user marker 💬
    let review_wt = repo.add_worktree_with_commit(
        "review-ui",
        "component.tsx",
        "// UI component",
        "Add dashboard component",
    );
    // Add uncommitted changes
    std::fs::write(review_wt.join("styles.css"), "/* pending styles */").unwrap();
    // Set user marker
    repo.set_marker("review-ui", "💬");

    // Branch with uncommitted changes only (no user marker)
    let wip_wt = repo.add_worktree("wip-docs");
    std::fs::write(wip_wt.join("README.md"), "# Documentation").unwrap();
}

#[rstest]
fn test_list_with_user_marker(mut repo: TestRepo) {
    setup_user_marker_example(&mut repo);
    assert_cmd_snapshot!(list_snapshots::command_readme(&repo, repo.root_path()));
}

#[rstest]
fn test_list_json_with_user_marker(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");
    repo.commit_with_age("Initial commit", DAY);

    // Worktree with user marker (emoji only)
    repo.add_worktree("with-status");

    // Set user marker (branch-keyed)
    repo.set_marker("with-status", "🔧");

    // Worktree without user marker
    repo.add_worktree("without-status");

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--format=json");
        cmd
    });
}

/// Extract the populated Status cell from the all-gates fixture below.
/// Its ASCII marker leaves the column padding as runs of two or more spaces.
fn status_cell(table: &str, branch: &str) -> String {
    let fields = table
        .lines()
        .map(|line| {
            line.split("  ")
                .map(str::trim)
                .filter(|field| !field.is_empty())
                .collect::<Vec<_>>()
        })
        .find(|fields| fields.first().is_some_and(|f| f.ends_with(branch)))
        .unwrap_or_else(|| panic!("no row for {branch:?}:\n{table}"));
    fields[1].chars().filter(|c| !c.is_whitespace()).collect()
}

/// Both JSON schemas follow the rendered Status column's gate order.
/// The fixture populates every gate: an off-template worktree path, commits
/// missing from main and upstream, an uncommitted edit, and an ASCII marker.
#[rstest]
fn test_list_json_symbols_follow_status_column(#[from(repo_with_remote)] mut repo: TestRepo) {
    use ansi_str::AnsiStr;

    let off_template = repo
        .root_path()
        .parent()
        .expect("repo has a parent directory")
        .join("off-template");
    let feature = repo.add_worktree_at_path("feature", &off_template);
    repo.commit_in_worktree(&feature, "feature.txt", "one\n", "Add feature file");
    repo.run_git_in(&feature, &["push", "-u", "origin", "feature"]);
    repo.commit_in_worktree(&feature, "second.txt", "two\n", "Add second file");
    std::fs::write(feature.join("feature.txt"), "edited\n").unwrap();
    repo.set_marker("feature", "*");

    let run = |args: &[&str]| {
        let output = repo
            .wt_command()
            .args(args)
            .current_dir(repo.root_path())
            .output()
            .unwrap();
        assert!(output.status.success(), "wt {args:?} should succeed");
        output.stdout
    };

    repo.write_test_config("[list]\njson-schema = 2\n");
    let table = String::from_utf8_lossy(&run(&["list"]))
        .ansi_strip()
        .into_owned();
    let rendered = status_cell(&table, "feature");
    assert_eq!(rendered, "!⚐↑⇡*", "every gate populated:\n{table}");

    let envelope: serde_json::Value =
        serde_json::from_slice(&run(&["list", "--format=json"])).unwrap();
    let schema_2 = envelope["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|item| item["branch"] == "feature")
        .expect("feature row")["display"]["symbols"]
        .as_str()
        .expect("symbols")
        .to_string();
    assert_eq!(schema_2, rendered, "schema 2 follows the rendered order");

    repo.write_test_config("[list]\njson-schema = 1\n");
    let items: Vec<serde_json::Value> =
        serde_json::from_slice(&run(&["list", "--format=json"])).unwrap();
    let schema_1 = items
        .iter()
        .find(|item| item["branch"] == "feature")
        .expect("feature row")["symbols"]
        .as_str()
        .expect("symbols")
        .to_string();
    assert_eq!(schema_1, rendered, "schema 1 follows the rendered order");
}

/// Schema 2 reports the branch marker as its own `marker` field, and folds
/// it into `display.symbols` the way the table folds it into the Status
/// column. A branch with no marker set omits the field entirely.
#[rstest]
fn test_list_json_schema_2_with_user_marker(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 2\n");
    repo.commit_with_age("Initial commit", DAY);

    repo.add_worktree("with-status");
    repo.set_marker("with-status", "🔧");
    repo.add_worktree("without-status");

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--format=json");
        cmd
    });
}

#[rstest]
fn test_list_json_with_git_operation(mut repo: TestRepo) {
    // Test JSON output includes git_operation field when worktree is in rebase state

    // Create initial commit with a file that will conflict
    std::fs::write(
        repo.root_path().join("conflict.txt"),
        "original line 1\noriginal line 2\n",
    )
    .unwrap();
    repo.commit("Initial commit");

    // Create feature worktree
    let feature = repo.add_worktree_with_commit(
        "feature",
        "conflict.txt",
        "feature line 1\nfeature line 2\n",
        "Feature changes",
    );

    // Main makes conflicting changes
    std::fs::write(
        repo.root_path().join("conflict.txt"),
        "main line 1\nmain line 2\n",
    )
    .unwrap();
    repo.run_git(&["add", "."]);
    repo.run_git(&["commit", "-m", "Main conflicting changes"]);

    // Start rebase which will create conflicts and git operation state
    let rebase_output = repo
        .git_command()
        .current_dir(&feature)
        .args(["rebase", "main"])
        .run()
        .unwrap();

    // Rebase should fail with conflicts - verify we're in rebase state
    assert!(
        !rebase_output.status.success(),
        "Rebase should fail with conflicts"
    );

    std::fs::OpenOptions::new()
        .write(true)
        .open(feature.join("conflict.txt"))
        .unwrap()
        .set_modified(
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(worktrunk::testing::TEST_EPOCH),
        )
        .unwrap();

    // JSON output should show git_operation: "rebase" for the feature worktree
    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--format=json");
        cmd
    });
}

/// A bisect is the plainest of the operations that had no symbol of their own
/// before every operation folded into `↻`: it leaves HEAD on the branch and the
/// working tree clean, so nothing else in the Status cell stands in for it.
/// JSON still names the operation the symbol no longer distinguishes.
#[rstest]
fn test_list_shows_symbol_for_bisect(mut repo: TestRepo) {
    let feature = repo.add_worktree("bisecting");
    repo.git_command()
        .current_dir(&feature)
        .args(["bisect", "start"])
        .run()
        .unwrap();

    assert_cmd_snapshot!(
        "list_bisect_symbol",
        list_snapshots::command(&repo, repo.root_path())
    );
    assert_cmd_snapshot!("list_bisect_json", {
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--format=json");
        cmd
    });
}

#[rstest]
fn test_list_branch_only_with_status(repo: TestRepo) {
    // Test that branch-only entries (no worktree) can display branch-keyed status

    // Create a branch-only entry (no worktree)
    repo.run_git(&["branch", "branch-only"]);

    // Set branch-keyed status for the branch-only entry
    repo.set_marker("branch-only", "🌿");

    // Use --branches flag to show branch-only entries
    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--branches");
        cmd
    });
}

#[rstest]
fn test_list_user_marker_with_special_characters(mut repo: TestRepo) {
    // Test with single emoji
    repo.add_worktree("emoji");
    repo.set_marker("emoji", "🔄");

    // Test with compound emoji (multi-codepoint)
    repo.add_worktree("multi");
    repo.set_marker("multi", "👨‍💻");

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

// =============================================================================
// Quick Start Examples
// =============================================================================
//
// These functions create minimal repos for Quick Start documentation.
// The examples show the simplest workflow: create → list → merge.

/// Set up a minimal repo with just main branch.
///
/// Creates a simple codebase:
/// - README.md with project description
/// - lib.rs with a simple function
/// - Remote configured and pushed
///
/// Used as base for both Quick Start and full README examples.
fn setup_quickstart_base(repo: &mut TestRepo) {
    repo.remove_fixture_worktrees();

    // Suppress the "customize worktree locations" hint for clean snapshots
    repo.run_git(&["config", "worktrunk.hints.worktree-path", "true"]);

    // Simple README
    std::fs::write(
        repo.root_path().join("README.md"),
        "# My Project\n\nA Rust application.\n",
    )
    .unwrap();

    // Simple lib.rs
    std::fs::write(
        repo.root_path().join("lib.rs"),
        r#"/// Adds two numbers.
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_add() {
        assert_eq!(add(2, 3), 5);
    }
}
"#,
    )
    .unwrap();

    repo.run_git(&["add", "README.md", "lib.rs"]);
    repo.commit_staged_with_age("Initial commit", DAY, repo.root_path());
    repo.setup_remote("main");
}

/// Set up a Quick Start example repo with main + feature-auth.
///
/// Creates a scenario with a committed feature branch plus staged WIP:
/// - main: Initial codebase (1 commit behind remote)
/// - feature-auth: 1 commit ahead of main + staged WIP changes (adds + removes)
///
/// The staged WIP extends auth.rs and restructures lib.rs, producing both
/// additions and deletions in @± to showcase more of `wt list`.
///
/// Returns the feature-auth worktree path.
fn setup_quickstart_repo(repo: &mut TestRepo) -> std::path::PathBuf {
    setup_quickstart_base(repo);

    // Create feature-auth worktree
    let feature_auth = repo.add_worktree("feature-auth");

    // === Commit: Add authentication module (1 commit ahead of main) ===
    std::fs::write(
        feature_auth.join("auth.rs"),
        r#"//! Authentication module for user session management.

use std::time::{Duration, SystemTime};

/// A user session with token and expiry.
pub struct Session {
    token: String,
    expires_at: SystemTime,
}

impl Session {
    /// Creates a new session with the given token and TTL.
    pub fn new(token: String, ttl: Duration) -> Self {
        Self {
            token,
            expires_at: SystemTime::now() + ttl,
        }
    }

    /// Returns true if the session has not expired.
    pub fn is_valid(&self) -> bool {
        SystemTime::now() < self.expires_at
    }

    /// Validates the token format.
    pub fn validate_token(token: &str) -> bool {
        token.len() >= 32 && token.chars().all(|c| c.is_ascii_alphanumeric())
    }
}
"#,
    )
    .unwrap();

    let lib_content = std::fs::read_to_string(feature_auth.join("lib.rs")).unwrap();
    std::fs::write(
        feature_auth.join("lib.rs"),
        format!("mod auth;\n\n{}", lib_content),
    )
    .unwrap();

    repo.run_git_in(&feature_auth, &["add", "auth.rs", "lib.rs"]);
    repo.commit_staged_with_age("Add authentication module", 2 * HOUR, &feature_auth);

    // === Staged WIP: extend auth + restructure lib (produces both +N and -N in @±) ===

    // Extend auth.rs with is_authenticated and tests
    std::fs::write(
        feature_auth.join("auth.rs"),
        r#"//! Authentication module for user session management.

use std::time::{Duration, SystemTime};

/// A user session with token and expiry.
pub struct Session {
    token: String,
    expires_at: SystemTime,
}

impl Session {
    /// Creates a new session with the given token and TTL.
    pub fn new(token: String, ttl: Duration) -> Self {
        Self {
            token,
            expires_at: SystemTime::now() + ttl,
        }
    }

    /// Returns true if the session has not expired.
    pub fn is_valid(&self) -> bool {
        SystemTime::now() < self.expires_at
    }

    /// Validates the token format.
    pub fn validate_token(token: &str) -> bool {
        token.len() >= 32 && token.chars().all(|c| c.is_ascii_alphanumeric())
    }
}

/// Checks if user is authenticated with a valid session.
pub fn is_authenticated(session: Option<&Session>) -> bool {
    session.map(|s| s.is_valid()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_validity() {
        let session = Session::new("a".repeat(32), Duration::from_secs(3600));
        assert!(session.is_valid());
    }

    #[test]
    fn test_validate_token() {
        assert!(!Session::validate_token("short"));
        assert!(Session::validate_token(&"x".repeat(32)));
    }
}
"#,
    )
    .unwrap();

    // Restructure lib.rs: remove test module, add pub use + init
    std::fs::write(
        feature_auth.join("lib.rs"),
        r#"mod auth;

pub use auth::Session;

/// Adds two numbers.
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

/// Initializes the application with default settings.
pub fn init() -> bool {
    true
}
"#,
    )
    .unwrap();

    repo.run_git_in(&feature_auth, &["add", "auth.rs", "lib.rs"]);

    feature_auth
}

// =============================================================================
// Full README Examples
// =============================================================================

/// Set up a repo for README examples showing realistic worktree states.
///
/// **Project context**: API modernization — migrating from legacy handlers to REST,
/// hardening auth before v2 launch.
///
/// ## Branch Narratives
///
/// **`@ feature-api`** — REST migration in progress
///   Midway through migrating from function-based handlers to a REST module.
///   Staged the new controller base class; still removing the legacy dispatcher.
///   Three commits ready to push once local tests pass.
///   - `+234 -24` ^…± — Major refactoring: new Router, handlers, middleware (~250 LOC)
///   - `+` staged, `↑⇡` ahead of main and remote, `⇡3` unpushed commits
///
/// **`^ main`**
///   Teammate merged the auth hotfix while you were refactoring.
///   Need to pull and rebase feature-api before continuing.
///   - `⇣1` behind remote
///
/// **`+ fix-auth`** — Token validation hardening
///   Replaced manual token parsing with constant-time comparison and added rate limiting.
///   Pushed and CI green — waiting on security review before merge.
///   - `+25 -11` ^…± — Deleted insecure validation, added proper checks
///   - `|` in sync with remote, ready for merge
///
/// **`exp`** — GraphQL spike
///   Spike branch exploring GraphQL for the subscription API. Added schema definitions
///   and proof-of-concept resolvers with Query, Mutation, and Subscription roots.
///   - `+137` ^…± — Schema types, resolvers, pagination (~140 LOC)
///   - `⎇` branch without worktree
///
/// **`wip`** — REST docs (stale)
///   Started API docs last week but got pulled away. Main has since moved on
///   (fix-auth was merged). Needs rebase before continuing.
///   - `↓1` behind main — main advanced while branch was idle
///   - `+33` ^…± — Doc skeleton with structure
///   - `⎇` branch without worktree
///
/// Returns feature_api_path for running commands from feature-api.
///
/// NOTE: This function is used for doc generation. It removes fixture worktrees
/// to produce clean output for README/docs. If you need the fixture worktrees,
/// use a different setup function.
fn setup_readme_example_repo(repo: &mut TestRepo) -> std::path::PathBuf {
    // Start with clean base (removes fixture worktrees)
    repo.remove_fixture_worktrees();

    // === Set up main branch with initial codebase ===
    // Main has a working API with security issues that fix-auth will harden
    std::fs::write(
        repo.root_path().join("api.rs"),
        r#"//! API module - initial implementation
pub mod auth {
    // INSECURE: Manual string comparison vulnerable to timing attacks
    pub fn check_token(token: &str) -> bool {
        if token.is_empty() { return false; }
        // Just check format, no real validation
        token.len() > 0 && token.starts_with("tk_")
    }

    // INSECURE: No rate limiting, no audit logging
    pub fn validate_request(token: &str) -> bool {
        check_token(token)
    }

    // INSECURE: Tokens stored in plain text
    pub fn store_token(user_id: u32, token: &str) {
        std::fs::write(format!("/tmp/tokens/{}", user_id), token).ok();
    }
}

pub mod handlers {
    pub fn health() -> &'static str { "ok" }
    // Legacy endpoint - needs refactoring
    pub fn get_user(id: u32) -> String { format!("user:{}", id) }
    pub fn get_post(id: u32) -> String { format!("post:{}", id) }
}
"#,
    )
    .unwrap();
    repo.run_git(&["add", "api.rs"]);
    repo.commit_staged_with_age("Initial API implementation", DAY, repo.root_path());
    repo.setup_remote("main");

    // Make main behind its remote: push a teammate's commit, then reset local
    // Story: A teammate pushed a hotfix while we were working on features
    repo.commit_with_age("Fix production timeout issue", 2 * HOUR);
    repo.run_git(&["push", "origin", "main"]);
    repo.run_git(&["reset", "--hard", "HEAD~1"]);

    // === Create fix-auth worktree ===
    // Story: Security audit found the token validation was too weak.
    // This branch fixes it by replacing the permissive check with proper validation.
    let fix_auth = repo.add_worktree("fix-auth");

    // First commit: Replace weak validation with constant-time comparison
    std::fs::write(
        fix_auth.join("api.rs"),
        r#"//! API module - auth hardened
pub mod auth {
    use constant_time_eq::constant_time_eq;

    /// Validates token with constant-time comparison (timing attack resistant)
    pub fn check_token(token: &str) -> bool {
        if token.len() < 32 { return false; }
        if !token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') { return false; }
        let prefix = token.as_bytes().get(..3).unwrap_or(&[]);
        constant_time_eq(prefix, b"tk_")
    }

    /// Rate-limited request validation with audit logging
    pub fn validate_request(token: &str, client_ip: &str) -> Result<(), AuthError> {
        if is_rate_limited(client_ip) {
            log_auth_attempt(client_ip, "rate_limited");
            return Err(AuthError::RateLimited);
        }
        if !check_token(token) {
            log_auth_attempt(client_ip, "invalid_token");
            return Err(AuthError::InvalidToken);
        }
        Ok(())
    }
}

pub mod handlers {
    pub fn health() -> &'static str { "ok" }
    // Legacy endpoint - needs refactoring
    pub fn get_user(id: u32) -> String { format!("user:{}", id) }
    pub fn get_post(id: u32) -> String { format!("post:{}", id) }
}
"#,
    )
    .unwrap();
    repo.run_git_in(&fix_auth, &["add", "api.rs"]);
    repo.commit_staged_with_age("Harden token validation", 6 * HOUR, &fix_auth);

    // Second commit: Add secure token storage
    std::fs::write(
        fix_auth.join("api.rs"),
        r#"//! API module - auth hardened
pub mod auth {
    use constant_time_eq::constant_time_eq;

    /// Validates token with constant-time comparison (timing attack resistant)
    pub fn check_token(token: &str) -> bool {
        if token.len() < 32 { return false; }
        if !token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') { return false; }
        let prefix = token.as_bytes().get(..3).unwrap_or(&[]);
        constant_time_eq(prefix, b"tk_")
    }

    /// Rate-limited request validation with audit logging
    pub fn validate_request(token: &str, client_ip: &str) -> Result<(), AuthError> {
        if is_rate_limited(client_ip) {
            log_auth_attempt(client_ip, "rate_limited");
            return Err(AuthError::RateLimited);
        }
        if !check_token(token) {
            log_auth_attempt(client_ip, "invalid_token");
            return Err(AuthError::InvalidToken);
        }
        Ok(())
    }

    /// Stores token hash with per-user salt (never stores plaintext)
    pub fn store_token(user_id: u32, token: &str) -> Result<(), AuthError> {
        let salt = generate_salt(user_id);
        let hash = argon2_hash(token, &salt);
        db::tokens().insert(user_id, hash)?;
        Ok(())
    }
}

pub mod handlers {
    pub fn health() -> &'static str { "ok" }
    // Legacy endpoint - needs refactoring
    pub fn get_user(id: u32) -> String { format!("user:{}", id) }
    pub fn get_post(id: u32) -> String { format!("post:{}", id) }
}
"#,
    )
    .unwrap();
    repo.run_git_in(&fix_auth, &["add", "api.rs"]);
    repo.commit_staged_with_age("Add secure token storage", 5 * HOUR, &fix_auth);

    // Push fix-auth and sync with remote
    repo.run_git_in(&fix_auth, &["push", "-u", "origin", "fix-auth"]);

    // === Create feature-api worktree ===
    // Story: Major API refactoring - replacing the legacy handlers with a proper
    // REST structure. This involves deleting the old inline handlers and building
    // a modular system with middleware, validation, and caching.
    let feature_api = repo.add_worktree("feature-api");

    // First commit: Refactor api.rs - remove legacy handlers, add module structure
    // This replaces main's monolithic api.rs with a cleaner module layout
    std::fs::write(
        feature_api.join("api.rs"),
        r#"//! API module - refactored for REST architecture
//!
//! This module provides the public interface for the REST API.
//! All handlers have been moved to dedicated route modules.

pub mod routes;
pub mod middleware;
pub mod errors;

// Re-export commonly used types
pub use routes::{Router, Route, Handler};
pub use middleware::{RequestContext, ResponseBuilder};
pub use errors::{ApiError, ApiResult};
"#,
    )
    .unwrap();
    std::fs::write(
        feature_api.join("routes.rs"),
        r#"//! REST route definitions and handler implementations
use crate::middleware::{RequestContext, ResponseBuilder};
use crate::errors::{ApiError, ApiResult};

pub struct Router {
    routes: Vec<Route>,
}

pub struct Route {
    method: Method,
    path: String,
    handler: Box<dyn Handler>,
}

pub trait Handler: Send + Sync {
    fn handle(&self, ctx: &RequestContext) -> ApiResult<ResponseBuilder>;
}

impl Router {
    pub fn new() -> Self {
        Self { routes: Vec::new() }
    }

    pub fn get<H: Handler + 'static>(&mut self, path: &str, handler: H) -> &mut Self {
        self.routes.push(Route {
            method: Method::Get,
            path: path.to_string(),
            handler: Box::new(handler),
        });
        self
    }

    pub fn post<H: Handler + 'static>(&mut self, path: &str, handler: H) -> &mut Self {
        self.routes.push(Route {
            method: Method::Post,
            path: path.to_string(),
            handler: Box::new(handler),
        });
        self
    }

    pub fn route(&self, method: Method, path: &str) -> Option<&dyn Handler> {
        self.routes.iter()
            .find(|r| r.method == method && r.path == path)
            .map(|r| r.handler.as_ref())
    }
}

// Health check endpoint
pub struct HealthHandler;
impl Handler for HealthHandler {
    fn handle(&self, _ctx: &RequestContext) -> ApiResult<ResponseBuilder> {
        Ok(ResponseBuilder::new().status(200).body("ok"))
    }
}

// User endpoints
pub struct GetUserHandler;
impl Handler for GetUserHandler {
    fn handle(&self, ctx: &RequestContext) -> ApiResult<ResponseBuilder> {
        let user_id = ctx.param("id").ok_or(ApiError::BadRequest)?;
        // Fetch user from database
        Ok(ResponseBuilder::new().status(200).json(&user_id))
    }
}

pub struct ListUsersHandler;
impl Handler for ListUsersHandler {
    fn handle(&self, ctx: &RequestContext) -> ApiResult<ResponseBuilder> {
        let limit = ctx.query("limit").unwrap_or(20);
        let offset = ctx.query("offset").unwrap_or(0);
        // Paginated user list
        Ok(ResponseBuilder::new().status(200).json(&(limit, offset)))
    }
}

// Post endpoints
pub struct GetPostHandler;
impl Handler for GetPostHandler {
    fn handle(&self, ctx: &RequestContext) -> ApiResult<ResponseBuilder> {
        let post_id = ctx.param("id").ok_or(ApiError::BadRequest)?;
        Ok(ResponseBuilder::new().status(200).json(&post_id))
    }
}

pub struct CreatePostHandler;
impl Handler for CreatePostHandler {
    fn handle(&self, ctx: &RequestContext) -> ApiResult<ResponseBuilder> {
        let body = ctx.body().ok_or(ApiError::BadRequest)?;
        // Validate and create post
        Ok(ResponseBuilder::new().status(201).json(&body))
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Method { Get, Post, Put, Delete }
"#,
    )
    .unwrap();
    repo.run_git_in(&feature_api, &["add", "api.rs", "routes.rs"]);
    repo.commit_staged_with_age("Refactor API to REST modules", 4 * HOUR, &feature_api);
    repo.run_git_in(&feature_api, &["push", "-u", "origin", "feature-api"]);

    // More commits (ahead of remote - unpushed local work)
    std::fs::write(
        feature_api.join("middleware.rs"),
        r#"//! Middleware stack for request processing
use std::time::Instant;
use std::collections::HashMap;

/// Context passed through the middleware chain
pub struct RequestContext {
    pub user_id: Option<u32>,
    pub started_at: Instant,
    pub headers: HashMap<String, String>,
    pub params: HashMap<String, String>,
    pub query: HashMap<String, String>,
    body: Option<Vec<u8>>,
}

impl RequestContext {
    pub fn new() -> Self {
        Self {
            user_id: None,
            started_at: Instant::now(),
            headers: HashMap::new(),
            params: HashMap::new(),
            query: HashMap::new(),
            body: None,
        }
    }

    pub fn param(&self, key: &str) -> Option<&str> {
        self.params.get(key).map(|s| s.as_str())
    }

    pub fn query<T: std::str::FromStr>(&self, key: &str) -> Option<T> {
        self.query.get(key).and_then(|s| s.parse().ok())
    }

    pub fn body(&self) -> Option<&[u8]> {
        self.body.as_deref()
    }

    pub fn header(&self, key: &str) -> Option<&str> {
        self.headers.get(key).map(|s| s.as_str())
    }
}

/// Builder for HTTP responses
pub struct ResponseBuilder {
    status: u16,
    headers: HashMap<String, String>,
    body: Option<Vec<u8>>,
}

impl ResponseBuilder {
    pub fn new() -> Self {
        Self {
            status: 200,
            headers: HashMap::new(),
            body: None,
        }
    }

    pub fn status(mut self, code: u16) -> Self {
        self.status = code;
        self
    }

    pub fn header(mut self, key: &str, value: &str) -> Self {
        self.headers.insert(key.to_string(), value.to_string());
        self
    }

    pub fn body(mut self, content: &str) -> Self {
        self.body = Some(content.as_bytes().to_vec());
        self
    }

    pub fn json<T: serde::Serialize>(mut self, value: &T) -> Self {
        self.headers.insert("Content-Type".into(), "application/json".into());
        self.body = serde_json::to_vec(value).ok();
        self
    }
}

/// Timing middleware for performance monitoring
pub fn timing<F, R>(name: &str, f: F) -> R where F: FnOnce() -> R {
    let start = Instant::now();
    let result = f();
    log::debug!("{} completed in {:?}", name, start.elapsed());
    result
}

/// Authentication middleware
pub fn authenticate(ctx: &mut RequestContext) -> Result<(), AuthError> {
    let token = ctx.header("Authorization")
        .and_then(|h| h.strip_prefix("Bearer "))
        .ok_or(AuthError::MissingToken)?;

    let user_id = validate_token(token)?;
    ctx.user_id = Some(user_id);
    Ok(())
}

fn validate_token(token: &str) -> Result<u32, AuthError> {
    // Token validation logic
    if token.len() < 32 { return Err(AuthError::InvalidToken); }
    Ok(1) // Placeholder
}

pub enum AuthError { MissingToken, InvalidToken }
"#,
    )
    .unwrap();
    repo.run_git_in(&feature_api, &["add", "middleware.rs"]);
    repo.commit_staged_with_age("Add request middleware", 3 * HOUR, &feature_api);

    std::fs::write(
        feature_api.join("validation.rs"),
        r#"//! Request validation
pub fn validate(body: &[u8], headers: &Headers) -> Result<(), Error> {
    if body.is_empty() { return Err(Error::EmptyBody); }
    if body.len() > MAX_SIZE { return Err(Error::TooLarge); }
    if !headers.contains_key("Authorization") { return Err(Error::Unauthorized); }
    Ok(())
}
"#,
    )
    .unwrap();
    repo.run_git_in(&feature_api, &["add", "validation.rs"]);
    repo.commit_staged_with_age("Add request validation", 2 * HOUR, &feature_api);

    std::fs::write(
        feature_api.join("tests.rs"),
        r#"//! API tests
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_health() { assert_eq!(routes::health(), "ok"); }

    #[test]
    fn test_validation_empty() {
        assert!(validation::validate(&[], &headers()).is_err());
    }
}
"#,
    )
    .unwrap();
    repo.run_git_in(&feature_api, &["add", "tests.rs"]);
    repo.commit_staged_with_age("Add API tests", 30 * MINUTE, &feature_api);

    // Staged changes: new files + refactor existing (creates mixed +/- for @±)
    // Adding caching and rate limiting, plus refactoring validation
    std::fs::write(
        feature_api.join("cache.rs"),
        r#"//! Caching layer
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub struct Cache<T> {
    store: HashMap<String, (T, Instant)>,
    ttl: Duration,
}

impl<T: Clone> Cache<T> {
    pub fn new(ttl_secs: u64) -> Self {
        Self { store: HashMap::new(), ttl: Duration::from_secs(ttl_secs) }
    }
    pub fn get(&self, key: &str) -> Option<T> {
        self.store.get(key).and_then(|(v, t)| {
            if t.elapsed() < self.ttl { Some(v.clone()) } else { None }
        })
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        feature_api.join("rate_limit.rs"),
        r#"//! Rate limiting
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub struct RateLimiter {
    requests: HashMap<String, Vec<Instant>>,
    window: Duration,
    limit: u32,
}

impl RateLimiter {
    pub fn check(&mut self, key: &str) -> bool {
        let now = Instant::now();
        let reqs = self.requests.entry(key.to_string()).or_default();
        reqs.retain(|t| now.duration_since(*t) < self.window);
        reqs.len() < self.limit as usize
    }
}
"#,
    )
    .unwrap();
    // Refactor validation.rs to use the new error types
    std::fs::write(
        feature_api.join("validation.rs"),
        r#"//! Request validation (refactored)
use crate::error::ValidationError;

pub fn validate(body: &[u8], headers: &Headers) -> Result<(), ValidationError> {
    validate_body(body)?;
    validate_headers(headers)?;
    Ok(())
}

fn validate_body(body: &[u8]) -> Result<(), ValidationError> {
    if body.is_empty() { return Err(ValidationError::Empty); }
    if body.len() > MAX_SIZE { return Err(ValidationError::TooLarge); }
    Ok(())
}

fn validate_headers(h: &Headers) -> Result<(), ValidationError> {
    h.get("Authorization").ok_or(ValidationError::Unauthorized)?;
    Ok(())
}
"#,
    )
    .unwrap();
    repo.run_git_in(
        &feature_api,
        &["add", "cache.rs", "rate_limit.rs", "validation.rs"],
    );

    // === Create branches without worktrees ===
    // These demonstrate the --branches flag showing branch-only entries

    // Create 'exp' branch with commits (experimental GraphQL work)
    // Narrative: Someone explored GraphQL as an alternative to REST, got pretty far with
    // schema design and resolvers, but the team decided to stick with REST for now.
    let exp_wt = repo.root_path().parent().unwrap().join("temp-exp");
    repo.run_git(&["worktree", "add", "-b", "exp", exp_wt.to_str().unwrap()]);

    std::fs::write(
        exp_wt.join("graphql.rs"),
        r#"//! GraphQL schema exploration - evaluating GraphQL for real-time subscriptions
//!
//! This spike branch explores whether GraphQL could replace REST for the subscription
//! API. Key evaluation criteria:
//! - Real-time updates via subscriptions
//! - Efficient data fetching (avoid over-fetching)
//! - Type safety with code generation

use async_graphql::*;

/// Core user type with all fields exposed via GraphQL
#[derive(SimpleObject, Clone)]
pub struct User {
    pub id: ID,
    pub name: String,
    pub email: String,
    pub avatar_url: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Blog post with author relationship
#[derive(SimpleObject, Clone)]
pub struct Post {
    pub id: ID,
    pub title: String,
    pub body: String,
    pub author: User,
    pub published_at: Option<DateTime<Utc>>,
    pub tags: Vec<String>,
}

/// Comment on a post
#[derive(SimpleObject, Clone)]
pub struct Comment {
    pub id: ID,
    pub body: String,
    pub author: User,
    pub post_id: ID,
    pub created_at: DateTime<Utc>,
}

/// Subscription events for real-time updates
#[derive(Clone)]
pub enum SubscriptionEvent {
    PostCreated(Post),
    PostUpdated(Post),
    CommentAdded { post_id: ID, comment: Comment },
}

/// Pagination support
#[derive(InputObject)]
pub struct PaginationInput {
    pub limit: Option<i32>,
    pub offset: Option<i32>,
    pub cursor: Option<String>,
}

#[derive(SimpleObject)]
pub struct PageInfo {
    pub has_next_page: bool,
    pub has_previous_page: bool,
    pub start_cursor: Option<String>,
    pub end_cursor: Option<String>,
}
"#,
    )
    .unwrap();
    repo.run_git_in(&exp_wt, &["add", "graphql.rs"]);
    repo.commit_staged_with_age("Explore GraphQL schema design", 2 * DAY, &exp_wt);

    std::fs::write(
        exp_wt.join("resolvers.rs"),
        r#"//! GraphQL resolvers - Query, Mutation, and Subscription roots
use crate::graphql::*;
use async_graphql::*;

pub struct QueryRoot;

#[Object]
impl QueryRoot {
    /// Fetch a single user by ID
    async fn user(&self, ctx: &Context<'_>, id: ID) -> Result<Option<User>> {
        let db = ctx.data::<Database>()?;
        Ok(db.get_user(&id).await?)
    }

    /// List users with pagination
    async fn users(&self, ctx: &Context<'_>, pagination: Option<PaginationInput>) -> Result<Vec<User>> {
        let db = ctx.data::<Database>()?;
        let page = pagination.unwrap_or_default();
        Ok(db.list_users(page.limit.unwrap_or(20), page.offset.unwrap_or(0)).await?)
    }

    /// Fetch a single post by ID
    async fn post(&self, ctx: &Context<'_>, id: ID) -> Result<Option<Post>> {
        let db = ctx.data::<Database>()?;
        Ok(db.get_post(&id).await?)
    }

    /// List posts with optional author filter
    async fn posts(&self, ctx: &Context<'_>, author_id: Option<ID>) -> Result<Vec<Post>> {
        let db = ctx.data::<Database>()?;
        match author_id {
            Some(id) => Ok(db.posts_by_author(&id).await?),
            None => Ok(db.list_posts().await?),
        }
    }
}

pub struct MutationRoot;

#[Object]
impl MutationRoot {
    /// Create a new post
    async fn create_post(&self, ctx: &Context<'_>, title: String, body: String) -> Result<Post> {
        let db = ctx.data::<Database>()?;
        let user = ctx.data::<AuthenticatedUser>()?;
        let post = db.create_post(user.id.clone(), title, body).await?;
        Ok(post)
    }

    /// Add a comment to a post
    async fn add_comment(&self, ctx: &Context<'_>, post_id: ID, body: String) -> Result<Comment> {
        let db = ctx.data::<Database>()?;
        let user = ctx.data::<AuthenticatedUser>()?;
        let comment = db.add_comment(user.id.clone(), post_id, body).await?;
        Ok(comment)
    }
}

pub struct SubscriptionRoot;

#[Subscription]
impl SubscriptionRoot {
    /// Subscribe to new comments on a post
    async fn comment_added(&self, post_id: ID) -> impl Stream<Item = Comment> {
        todo!("Implement subscription stream")
    }

    /// Subscribe to all post updates
    async fn post_updates(&self) -> impl Stream<Item = Post> {
        todo!("Implement subscription stream")
    }
}
"#,
    )
    .unwrap();
    repo.run_git_in(&exp_wt, &["add", "resolvers.rs"]);
    repo.commit_staged_with_age("Add GraphQL resolvers scaffold", 2 * DAY, &exp_wt);

    // Remove the worktree but keep the branch
    repo.run_git(&["worktree", "remove", exp_wt.to_str().unwrap()]);

    // Create 'wip' branch with commits (work-in-progress docs)
    // Narrative: Someone started API docs last week. Main has since advanced
    // (fix-auth was merged), so wip is now behind and needs a rebase.

    // Save current main commit, then add a commit to main (simulating fix-auth merge)
    let wip_base = {
        let output = repo
            .git_command()
            .args(["rev-parse", "HEAD"])
            .run()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };

    // Add commit to main (simulating fix-auth being merged while wip was idle)
    repo.commit_with_age("Merge fix-auth: hardened token validation", 4 * DAY);

    // Create wip from the earlier commit (before main advanced)
    let wip_wt = repo.root_path().parent().unwrap().join("temp-wip");
    repo.run_git(&[
        "worktree",
        "add",
        "-b",
        "wip",
        wip_wt.to_str().unwrap(),
        &wip_base,
    ]);

    std::fs::write(
        wip_wt.join("API.md"),
        r#"# API Documentation

## Overview

This document describes the REST API endpoints for the application.

## Authentication

All endpoints require a valid Bearer token in the `Authorization` header.

```
Authorization: Bearer <token>
```

## Endpoints

### Users

- `GET /users` - List all users (paginated)
- `GET /users/:id` - Get user by ID
- `POST /users` - Create new user

### Posts

- `GET /posts` - List all posts
- `GET /posts/:id` - Get post by ID
- `POST /posts` - Create new post

## Error Responses

All errors return JSON with `error` and `message` fields.

TODO: Add request/response examples for each endpoint
"#,
    )
    .unwrap();
    repo.run_git_in(&wip_wt, &["add", "API.md"]);
    repo.commit_staged_with_age("Start API documentation", 3 * DAY, &wip_wt);

    // Remove the worktree but keep the branch
    repo.run_git(&["worktree", "remove", wip_wt.to_str().unwrap()]);

    // === Create fix-typos worktree (already merged — shows dimmed as removable) ===
    // Story: A quick typo fix that was already squash-merged into main.
    // The worktree is still around and can be removed. Shows dimmed in list output.
    let fix_typos = repo.add_worktree("fix-typos");
    repo.run_git_in(&fix_typos, &["push", "-u", "origin", "fix-typos"]);
    mock_ci_status(repo, "fix-typos", "passed", "pr", false, Some(410));

    // === Mock CI status ===
    // CI requires --full flag, but we mock it so examples show realistic output
    // Note: main's CI is mocked AFTER the merge commit so the hash matches
    // main runs branch CI (no PR) — renders the bare `#`
    mock_ci_status(repo, "main", "passed", "branch", false, None);
    mock_ci_status(repo, "fix-auth", "passed", "pr", false, Some(408));
    // feature-api has unpushed commits, so CI is stale (shows dimmed)
    mock_ci_status(repo, "feature-api", "running", "pr", true, Some(412));

    // === Mock LLM summaries ===
    // Summary requires --full + [list] summary = true + [commit.generation] command
    // Pre-populate the cache so tests don't need a real LLM
    repo.write_test_config(
        r#"
[list]
summary = true

[commit.generation]
command = "echo unused"
"#,
    );
    mock_summary_cache(
        repo,
        "fix-auth",
        Some(&fix_auth),
        "Harden auth with constant-time token validation",
    );
    mock_summary_cache(
        repo,
        "feature-api",
        Some(&feature_api),
        "Refactor API to REST architecture with middleware",
    );
    mock_summary_cache(repo, "exp", None, "Explore GraphQL schema and resolvers");
    mock_summary_cache(repo, "wip", None, "Start API documentation");

    feature_api
}

/// Mock CI status by writing to file-based cache.
///
/// `pr_number` also ratchets the `pr-number/max.json` width hint, so the CI
/// column renders at its steady-state width (as if a previous run had
/// already cached the number).
pub(crate) fn mock_ci_status(
    repo: &TestRepo,
    branch: &str,
    status: &str,
    source: &str,
    is_stale: bool,
    pr_number: Option<u64>,
) {
    // Get HEAD commit for the branch
    let output = repo
        .git_command()
        .args(["rev-parse", branch])
        .run()
        .unwrap();
    let head = String::from_utf8_lossy(&output.stdout).trim().to_string();

    // Build the cache JSON (matches CachedCiStatus struct)
    let number_json = pr_number
        .map(|n| format!(r##","number":{{"number":{n},"sigil":"#"}}"##))
        .unwrap_or_default();
    let cache_json = format!(
        r#"{{"status":{{"ci_status":"{}","source":"{}","is_stale":{}{}}},"checked_at":{},"head":"{}","branch":"{}"}}"#,
        status,
        source,
        is_stale,
        number_json,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        head,
        branch
    );

    // Get git common dir for cache location
    let output = repo
        .git_command()
        .args(["rev-parse", "--git-common-dir"])
        .run()
        .unwrap();
    let git_dir = String::from_utf8_lossy(&output.stdout).trim().to_string();

    // Resolve relative path if needed
    let git_path = if std::path::Path::new(&git_dir).is_absolute() {
        std::path::PathBuf::from(&git_dir)
    } else {
        repo.root_path().join(&git_dir)
    };

    // Create cache directory and write file
    let cache_dir = git_path.join("wt").join("cache").join("ci-status");
    std::fs::create_dir_all(&cache_dir).unwrap();

    // Use the same sanitization as production code for cache filenames
    let safe_branch = worktrunk::path::sanitize_for_filename(branch);
    let cache_file = cache_dir.join(format!("{safe_branch}.json"));
    std::fs::write(&cache_file, &cache_json).unwrap();

    // Ratchet the width hint like a real fetch would
    if let Some(n) = pr_number {
        let max_file_dir = git_path.join("wt").join("cache").join("pr-number");
        std::fs::create_dir_all(&max_file_dir).unwrap();
        let max_file = max_file_dir.join("max.json");
        let existing = std::fs::read_to_string(&max_file)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v["number"].as_u64())
            .unwrap_or(0);
        if n > existing {
            std::fs::write(&max_file, format!(r#"{{"number":{n}}}"#)).unwrap();
        }
    }
}

/// Mock summary cache by computing the real diff hash and writing a cache entry.
///
/// Mirrors `summary::generate_summary_core` — computes the combined diff
/// (branch + working tree), SHA-256-hashes it, and writes
/// `summary/{branch}/{hash}.json` with a CachedSummary body.
fn mock_summary_cache(
    repo: &TestRepo,
    branch: &str,
    worktree_path: Option<&std::path::Path>,
    summary: &str,
) {
    use sha2::{Digest, Sha256};
    use worktrunk::git::PlumbingDiff;

    // Compute combined diff (matching compute_combined_diff in summary.rs)
    let mut diff = String::new();

    // Branch diff: main...<branch>
    let head_output = repo
        .git_command()
        .args(["rev-parse", branch])
        .run()
        .unwrap();
    let head = String::from_utf8_lossy(&head_output.stdout)
        .trim()
        .to_string();
    let merge_base = repo.git_output(&["merge-base", "main", &head]);
    let patch_args = ["--find-renames", "--textconv", "--patch"];
    if let Ok(output) = repo
        .git_command()
        .args(PlumbingDiff::Tree.args(&["-r"]))
        .args(patch_args)
        .args([merge_base.as_str(), head.as_str()])
        .run()
    {
        let branch_diff = String::from_utf8_lossy(&output.stdout);
        diff.push_str(&branch_diff);
    }

    // Working tree diff (only if worktree exists)
    if let Some(wt_path) = worktree_path {
        let wt_str = wt_path.display().to_string();
        if let Ok(output) = repo
            .git_command()
            .args(["-C", &wt_str])
            .args(PlumbingDiff::Index.args(&[]))
            .args(patch_args)
            .arg("HEAD")
            .run()
        {
            let wt_diff = String::from_utf8_lossy(&output.stdout);
            if !wt_diff.trim().is_empty() {
                diff.push_str(&wt_diff);
            }
        }
    }

    // SHA-256 prefix (matches summary::hash_diff — first 16 hex chars).
    let mut hasher = Sha256::new();
    hasher.update(diff.as_bytes());
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut diff_hash = String::with_capacity(16);
    for &b in digest.iter().take(8) {
        diff_hash.push(HEX[(b >> 4) as usize] as char);
        diff_hash.push(HEX[(b & 0xf) as usize] as char);
    }

    // Write cache file
    let cache_json = format!(
        r#"{{"summary":"{}","branch":"{}","generated_at":0}}"#,
        summary, branch
    );

    let output = repo
        .git_command()
        .args(["rev-parse", "--git-common-dir"])
        .run()
        .unwrap();
    let git_dir = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let git_path = if std::path::Path::new(&git_dir).is_absolute() {
        std::path::PathBuf::from(&git_dir)
    } else {
        repo.root_path().join(&git_dir)
    };

    let safe_branch = worktrunk::path::sanitize_for_filename(branch);
    let branch_dir = git_path
        .join("wt")
        .join("cache")
        .join("summary")
        .join(&safe_branch);
    std::fs::create_dir_all(&branch_dir).unwrap();
    let cache_file = branch_dir.join(format!("{diff_hash}.json"));
    std::fs::write(&cache_file, &cache_json).unwrap();
}

// =============================================================================
// Quick Start Snapshot Tests
// =============================================================================

/// Generate Quick Start example: `wt switch --create feature-auth` output
///
/// Shows the switch output when creating a new worktree from main.
/// Sets WORKTRUNK_DIRECTIVE_CD_FILE to simulate shell integration being active,
/// which suppresses the "Cannot change directory" warning.
/// Output: tests/snapshots/integration__integration_tests__list__quickstart_switch.snap
#[rstest]
fn test_quickstart_switch(mut repo: TestRepo) {
    setup_quickstart_base(&mut repo);
    // Create a temp file for the directive outside the repo to avoid making main dirty
    let directive_file = repo
        .root_path()
        .parent()
        .unwrap()
        .join(".wt-directive-temp");
    std::fs::write(&directive_file, "").unwrap();
    assert_cmd_snapshot!("quickstart_switch", {
        let mut cmd = make_snapshot_cmd(&repo, "switch", &["--create", "feature-auth"], None);
        cmd.env("WORKTRUNK_DIRECTIVE_CD_FILE", &directive_file);
        cmd
    });
}

/// Generate Quick Start example: Simple `wt list` output
///
/// Shows minimal 2-worktree scenario: main + feature-auth.
/// Output: tests/snapshots/integration__integration_tests__list__quickstart_list.snap
#[rstest]
fn test_quickstart_list(mut repo: TestRepo) {
    let feature_auth = setup_quickstart_repo(&mut repo);
    assert_cmd_snapshot!(
        "quickstart_list",
        list_snapshots::command_readme(&repo, &feature_auth)
    );
}

/// Generate Quick Start example: `wt merge` output
///
/// Shows merge output when merging feature-auth into main.
/// Sets WORKTRUNK_DIRECTIVE_CD_FILE to simulate shell integration being active,
/// which suppresses the "Cannot change directory" warning.
/// Output: tests/snapshots/integration__integration_tests__list__quickstart_merge.snap
#[rstest]
fn test_quickstart_merge(mut repo: TestRepo) {
    setup_quickstart_base(&mut repo);

    // Ensure main worktree is completely clean (no staged or unstaged changes)
    repo.run_git(&["checkout", "--", "."]);
    repo.run_git(&["clean", "-fd"]);

    // Create feature-auth worktree with one commit
    let feature_auth = repo.add_worktree("feature-auth");

    // Add authentication module (full WIP version — all staged, no commit, for wt merge)
    std::fs::write(
        feature_auth.join("auth.rs"),
        r#"//! Authentication module for user session management.

use std::time::{Duration, SystemTime};

/// A user session with token and expiry.
pub struct Session {
    token: String,
    expires_at: SystemTime,
}

impl Session {
    /// Creates a new session with the given token and TTL.
    pub fn new(token: String, ttl: Duration) -> Self {
        Self {
            token,
            expires_at: SystemTime::now() + ttl,
        }
    }

    /// Returns true if the session has not expired.
    pub fn is_valid(&self) -> bool {
        SystemTime::now() < self.expires_at
    }

    /// Validates the token format.
    pub fn validate_token(token: &str) -> bool {
        token.len() >= 32 && token.chars().all(|c| c.is_ascii_alphanumeric())
    }
}

/// Checks if user is authenticated with a valid session.
pub fn is_authenticated(session: Option<&Session>) -> bool {
    session.map(|s| s.is_valid()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_validity() {
        let session = Session::new("a".repeat(32), Duration::from_secs(3600));
        assert!(session.is_valid());
    }

    #[test]
    fn test_validate_token() {
        assert!(!Session::validate_token("short"));
        assert!(Session::validate_token(&"x".repeat(32)));
    }
}
"#,
    )
    .unwrap();

    // Update lib.rs to include the new module
    let lib_content = std::fs::read_to_string(feature_auth.join("lib.rs")).unwrap();
    std::fs::write(
        feature_auth.join("lib.rs"),
        format!("mod auth;\n\n{}", lib_content),
    )
    .unwrap();

    // Stage files but don't commit - let wt merge do the committing
    repo.run_git_in(&feature_auth, &["add", "auth.rs", "lib.rs"]);

    // Create a temp file for the directive outside the repo to avoid making main dirty
    let directive_file = repo
        .root_path()
        .parent()
        .unwrap()
        .join(".wt-directive-temp");
    std::fs::write(&directive_file, "").unwrap();

    // Merge feature-auth into main
    assert_cmd_snapshot!("quickstart_merge", {
        let mut cmd = make_snapshot_cmd(&repo, "merge", &["main"], Some(&feature_auth));
        cmd.env("WORKTRUNK_DIRECTIVE_CD_FILE", &directive_file);
        // Inline generation command (the suite's standard mock): a binary
        // path here would bake the per-test temp dir into the snapshot's
        // env block, which redactions don't cover for this key.
        cmd.env(
            "WORKTRUNK_COMMIT__GENERATION__COMMAND",
            "cat >/dev/null && echo 'Add authentication module'",
        );
        cmd
    });
}

// =============================================================================
// Full README Snapshot Tests
// =============================================================================

/// Generate README example: Basic `wt list` output
///
/// Shows worktree states with status symbols, divergence, and remote tracking.
/// Uses narrower width (100 cols) to fit in doc site code blocks.
/// Output: tests/snapshots/integration__integration_tests__list__readme_example_list.snap
#[rstest]
fn test_readme_example_list(mut repo: TestRepo) {
    let feature_api = setup_readme_example_repo(&mut repo);
    assert_cmd_snapshot!(
        "readme_example_list",
        list_snapshots::command_readme(&repo, &feature_api)
    );
}

/// Generate README example: `wt list --full` output
///
/// Shows additional columns: ^…± (line diffs), CI status, and LLM summaries.
/// Uses the documentation width (99 cols) so the sample fits the site content column.
/// Output: tests/snapshots/integration__integration_tests__list__readme_example_list_full.snap
#[rstest]
fn test_readme_example_list_full(mut repo: TestRepo) {
    let feature_api = setup_readme_example_repo(&mut repo);
    assert_cmd_snapshot!("readme_example_list_full", {
        let mut cmd = list_snapshots::command_readme(&repo, &feature_api);
        cmd.arg("--full");
        cmd
    });
}

/// Generate README example: `wt list --branches --full` output
///
/// Shows branches without worktrees (⎇ symbol) alongside worktrees, plus CI status.
/// Uses the documentation width (99 cols) so the sample fits the site content column.
/// Output: tests/snapshots/integration__integration_tests__list__readme_example_list_branches.snap
#[rstest]
fn test_readme_example_list_branches(mut repo: TestRepo) {
    let feature_api = setup_readme_example_repo(&mut repo);
    assert_cmd_snapshot!("readme_example_list_branches", {
        let mut cmd = list_snapshots::command_readme(&repo, &feature_api);
        cmd.args(["--branches", "--full"]);
        cmd
    });
}

/// Generate config state marker example: `wt list` with user markers
///
/// Shows how user markers appear in the Status column alongside git symbols.
/// Used by `wt config state marker --help` and docs via placeholder expansion.
/// Output: tests/snapshots/integration__integration_tests__list__readme_example_list_marker.snap
#[rstest]
fn test_readme_example_list_marker(mut repo: TestRepo) {
    setup_user_marker_example(&mut repo);

    assert_cmd_snapshot!(
        "readme_example_list_marker",
        list_snapshots::command_readme(&repo, repo.root_path())
    );
}

/// Generate tips-patterns.md example: dev server per worktree workflow
///
/// Uses the realistic README example repo and adds URL config.
/// URLs appear dimmed (no servers running) - realistic for documentation.
#[rstest]
fn test_tips_dev_server_workflow(mut repo: TestRepo) {
    // Set up the realistic README example repo
    let _feature_api = setup_readme_example_repo(&mut repo);

    // Add project config with URL template for dev servers
    repo.write_project_config(
        r#"[post-start]
server = "npm run dev -- --port {{ branch | hash_port }} &"

[list]
url = "http://localhost:{{ branch | hash_port }}"
"#,
    );

    // Run from main worktree (URLs dim since no servers running)
    assert_cmd_snapshot!(
        "tips_dev_server_workflow",
        list_snapshots::command_readme(&repo, repo.root_path())
    );
}

#[rstest]
fn test_list_no_progressive_flag(mut repo: TestRepo) {
    repo.add_worktree("feature");

    // Explicitly force buffered mode
    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--no-progressive");
        cmd
    });
}

#[rstest]
fn test_list_progressive_with_branches(mut repo: TestRepo) {
    // Create worktrees
    repo.add_worktree("feature-a");

    // Create branches without worktrees
    repo.create_branch("orphan-1");
    repo.create_branch("orphan-2");

    // Critical: test that --branches works with --progressive
    // This ensures progressive mode supports the --branches flag
    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.args(["--progressive", "--branches"]);
        cmd
    });
}

#[rstest]
fn test_list_first_output_writes_buffered_stdout(mut repo: TestRepo) {
    repo.add_worktree("feature-bench");

    let output = list_snapshots::command(&repo, repo.root_path())
        .env("WORKTRUNK_FIRST_OUTPUT", "1")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "WORKTRUNK_FIRST_OUTPUT should exit 0: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.as_bytes().iter().filter(|&&b| b == b'\n').count(),
        1,
        "WORKTRUNK_FIRST_OUTPUT should emit exactly the first stdout line; stdout:\n{stdout}"
    );
    assert!(!stdout.trim().is_empty());
    assert!(output.stderr.is_empty());
}

// ============================================================================
// Task DAG Mode Tests
// ============================================================================
//
// insta_cmd pipes stdout, so `--progressive` resolves to buffered rendering
// here. These cover the parallel task collection; progressive rendering itself
// is tested on a PTY in list_progressive.rs.

#[rstest]
fn test_list_task_dag_full_with_diffs(mut repo: TestRepo) {
    // Create worktree with changes
    let feature_a = repo.add_worktree("feature-a");
    std::fs::write(feature_a.join("new.txt"), "content").unwrap();

    // Create another worktree with commits
    let _feature_b = repo.add_worktree_with_commit("feature-b", "file.txt", "test", "Test commit");

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.args(["--progressive", "--full"]);
        cmd
    });
}

#[rstest]
fn test_list_task_dag_with_upstream(mut repo: TestRepo) {
    repo.commit("Initial commit on main");
    repo.setup_remote("main");

    // Branch in sync
    let in_sync = repo.add_worktree("in-sync");
    repo.run_git_in(&in_sync, &["push", "-u", "origin", "in-sync"]);

    // Branch ahead
    let ahead = repo.add_worktree("ahead");
    repo.run_git_in(&ahead, &["push", "-u", "origin", "ahead"]);
    std::fs::write(ahead.join("ahead.txt"), "ahead").unwrap();
    repo.run_git_in(&ahead, &["add", "."]);
    repo.run_git_in(&ahead, &["commit", "-m", "Ahead commit"]);

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.args(["--progressive", "--full"]);
        cmd
    });
}

#[rstest]
fn test_list_task_dag_many_worktrees(mut repo: TestRepo) {
    // Create 10 worktrees to test parallel processing
    for i in 1..=10 {
        repo.add_worktree(&format!("feature-{}", i));
    }

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--progressive");
        cmd
    });
}

#[rstest]
fn test_list_task_dag_with_locked_worktree(mut repo: TestRepo) {
    repo.add_worktree("normal");
    repo.add_worktree("locked");
    repo.lock_worktree("locked", Some("Testing task DAG with locked worktree"));

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--progressive");
        cmd
    });
}

#[rstest]
fn test_list_with_c_flag(mut repo: TestRepo) {
    // Create some worktrees
    repo.add_worktree("feature-a");
    repo.add_worktree("feature-b");

    // Run wt -C <repo_path> list from a completely different directory
    assert_cmd_snapshot!("list_with_c_flag", {
        let mut cmd = wt_command();
        cmd.args(["-C", repo.root_path().to_str().unwrap(), "list"]);
        // Run from system temp dir to ensure -C is actually being used
        cmd.current_dir(std::env::temp_dir());
        cmd
    });
}

#[rstest]
fn test_list_large_diffs_alignment(mut repo: TestRepo) {
    // Worktree with large uncommitted changes and ahead commits
    // Use a longer branch name similar to user's "wli-sequence" to trigger column width
    let large_wt = repo.add_worktree("feature-changes");

    // Create a file with many lines for large diff
    let large_content = (1..=100)
        .map(|i| format!("line {}", i))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(large_wt.join("large.txt"), &large_content).unwrap();

    // Commit it
    repo.run_git_in(&large_wt, &["add", "."]);
    repo.run_git_in(&large_wt, &["commit", "-m", "Add 100 lines"]);

    // Add large uncommitted changes (both added and deleted lines)
    // Add a new file with many lines
    std::fs::write(large_wt.join("uncommitted.txt"), &large_content).unwrap();

    // Modify the existing file to create deletions
    let modified_content = (1..=50)
        .map(|i| format!("modified line {}", i))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(large_wt.join("large.txt"), &modified_content).unwrap();

    // Add another new file with many lines
    let another_large = (1..=80)
        .map(|i| format!("another line {}", i))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(large_wt.join("another.txt"), &another_large).unwrap();

    // Set user marker
    repo.set_marker("feature-changes", "🤖");

    // Worktree with short name to show gap before Status column
    let short_wt = repo.add_worktree("fix");
    std::fs::write(short_wt.join("quick.txt"), "quick fix").unwrap();

    // Set user marker for short branch
    repo.set_marker("fix", "💬");

    // Worktree with diverged status and working tree changes
    let diverged_wt = repo.add_worktree("diverged");

    // Commit some changes
    let diverged_content = (1..=60)
        .map(|i| format!("diverged line {}", i))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(diverged_wt.join("test.txt"), &diverged_content).unwrap();
    repo.run_git_in(&diverged_wt, &["add", "."]);
    repo.run_git_in(&diverged_wt, &["commit", "-m", "Diverged commit"]);

    // Add uncommitted changes
    let modified_diverged = (1..=40)
        .map(|i| format!("modified diverged line {}", i))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(diverged_wt.join("test.txt"), &modified_diverged).unwrap();

    // Set user marker
    repo.set_marker("diverged", "💬");

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

#[rstest]
fn test_list_status_column_padding_with_emoji(mut repo: TestRepo) {
    // Create worktree matching user's exact scenario: "wli-sequence"
    let wli_seq = repo.add_worktree("wli-sequence");

    // Create large working tree changes: +164, -111
    // Need ~164 added lines and ~111 deleted lines
    let initial_content = (1..=200)
        .map(|i| format!("original line {}", i))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(wli_seq.join("main.txt"), &initial_content).unwrap();

    repo.run_git_in(&wli_seq, &["add", "."]);
    repo.run_git_in(&wli_seq, &["commit", "-m", "Initial content"]);

    // Modify to create desired diff: remove ~111 lines, add different content
    let modified_content = (1..=89)
        .map(|i| format!("original line {}", i))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(wli_seq.join("main.txt"), &modified_content).unwrap();

    // Add new file with ~164 lines to get +164
    let new_content = (1..=164)
        .map(|i| format!("new line {}", i))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(wli_seq.join("new.txt"), &new_content).unwrap();

    // Set user marker emoji 🤖
    repo.set_marker("wli-sequence", "🤖");

    // Create "pr-link" worktree with different status (fewer symbols, same emoji type)
    let pr_link = repo.add_worktree("pr-link");

    // Commit to make it ahead
    std::fs::write(pr_link.join("pr.txt"), "pr content").unwrap();
    repo.run_git_in(&pr_link, &["add", "."]);
    repo.run_git_in(&pr_link, &["commit", "-m", "PR commit"]);

    // Set same emoji type
    repo.set_marker("pr-link", "🤖");

    // Create "main-symbol" with different emoji
    let main_sym = repo.add_worktree("main-symbol");
    std::fs::write(main_sym.join("sym.txt"), "symbol").unwrap();
    repo.run_git_in(&main_sym, &["add", "."]);
    repo.run_git_in(&main_sym, &["commit", "-m", "Symbol commit"]);

    repo.set_marker("main-symbol", "💬");

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

#[rstest]
fn test_list_maximum_working_tree_symbols(mut repo: TestRepo) {
    // Make all five kinds of working tree change at once: untracked,
    // modified, staged, renamed and deleted. The table's working tree position
    // renders only + (staged), ! (modified) and ? (untracked); renames (») and
    // deletions (✘) appear only in JSON, so this pins the position at 3 chars.

    let feature = repo.add_worktree("feature");

    // Create initial files to manipulate
    std::fs::write(feature.join("file-a.txt"), "original a").unwrap();
    std::fs::write(feature.join("file-b.txt"), "original b").unwrap();
    std::fs::write(feature.join("file-c.txt"), "original c").unwrap();
    std::fs::write(feature.join("file-d.txt"), "original d").unwrap();

    repo.run_git_in(&feature, &["add", "."]);
    repo.run_git_in(&feature, &["commit", "-m", "Add files"]);

    // 1. Create untracked file (?)
    std::fs::write(feature.join("untracked.txt"), "new file").unwrap();

    // 2. Modify tracked file without staging (!)
    std::fs::write(feature.join("file-a.txt"), "modified content").unwrap();

    // 3. Stage some changes (+)
    std::fs::write(feature.join("file-b.txt"), "staged changes").unwrap();
    repo.run_git_in(&feature, &["add", "file-b.txt"]);

    // 4. Rename a file and stage it
    repo.run_git_in(&feature, &["mv", "file-c.txt", "renamed-c.txt"]);

    // 5. Delete a file in index
    repo.run_git_in(&feature, &["rm", "file-d.txt"]);

    // Result should show: +!?
    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

/// A worktree at the default commit is `same_commit` while it holds any change,
/// including a rename, which adds and deletes no lines. `empty` says it is safe
/// to delete, which `wt remove` would refuse.
#[rstest]
fn test_list_renamed_file_is_not_empty(mut repo: TestRepo) {
    repo.commit("Add file.txt");
    let renamed = repo.add_worktree("renamed");
    repo.run_git_in(&renamed, &["mv", "file.txt", "moved.txt"]);
    repo.add_worktree("clean");

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .output()
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let state = |branch: &str| {
        let items = json["items"].as_array().unwrap();
        let item = items.iter().find(|item| item["branch"] == branch).unwrap();
        item["display"]["state"].clone()
    };
    assert_eq!(state("renamed"), "same_commit");
    assert_eq!(state("clean"), "empty");
}

#[rstest]
fn test_list_maximum_status_with_git_operation(mut repo: TestRepo) {
    // Test maximum status symbols with a conflicted rebase in progress. The
    // worktree state position shows one symbol by priority, so ✘ (conflicts)
    // hides ↻ (operation) and ⊞ (locked); ✗ (would conflict) likewise takes
    // the main state position over ↕ (diverged).

    // Create initial commit with a file that will conflict
    std::fs::write(
        repo.root_path().join("conflict.txt"),
        "original line 1\noriginal line 2\n",
    )
    .unwrap();
    std::fs::write(repo.root_path().join("shared.txt"), "shared content").unwrap();
    repo.commit("Initial commit");

    // Create feature worktree
    let feature = repo.add_worktree("feature");

    // Feature makes changes
    std::fs::write(
        feature.join("conflict.txt"),
        "feature line 1\nfeature line 2\n",
    )
    .unwrap();
    std::fs::write(feature.join("feature.txt"), "feature-specific content").unwrap();
    repo.run_git_in(&feature, &["add", "."]);
    repo.run_git_in(&feature, &["commit", "-m", "Feature changes"]);

    // Main makes conflicting changes
    std::fs::write(
        repo.root_path().join("conflict.txt"),
        "main line 1\nmain line 2\n",
    )
    .unwrap();
    std::fs::write(repo.root_path().join("main-only.txt"), "main content").unwrap();
    repo.run_git(&["add", "."]);
    repo.run_git(&["commit", "-m", "Main conflicting changes"]);

    // Start rebase which will create conflicts and git operation state
    let rebase_output = repo
        .git_command()
        .args(["rebase", "main"])
        .current_dir(&feature)
        .run()
        .unwrap();

    // Rebase should fail with conflicts - verify we're in rebase state
    assert!(
        !rebase_output.status.success(),
        "Rebase should fail with conflicts"
    );

    // Now add working tree symbols while in rebase state
    // 1. Untracked file (?)
    std::fs::write(feature.join("untracked.txt"), "untracked during rebase").unwrap();

    // 2. Modified file (!) - modify a non-conflicting file
    std::fs::write(feature.join("feature.txt"), "modified during rebase").unwrap();

    // 3. Staged file (+) - stage the conflict resolution
    std::fs::write(feature.join("new-staged.txt"), "staged during rebase").unwrap();
    repo.run_git_in(&feature, &["add", "new-staged.txt"]);

    // Lock the worktree (⊞, hidden behind ✘)
    repo.run_git(&["worktree", "lock", feature.to_str().unwrap()]);

    // Set user marker emoji (🤖)
    repo.set_marker("feature", "🤖");

    // Result should show: +!? (working tree) ✘ (conflicts) ✗ (would conflict) 🤖 (user marker)
    // Use --full to enable conflict detection
    assert_cmd_snapshot!("maximum_status_with_git_operation", {
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--full");
        cmd
    });
}

#[rstest]
fn test_list_maximum_status_symbols(mut repo: TestRepo) {
    // Test the maximum status symbols possible without a git operation:
    // +!? (3) + ⊞ (1) + ✗ (1) + ⇅ (1) + 🤖 (2) = 8 chars
    // ✗ (would conflict) takes the main state position over ↕ (diverged).

    // Create initial commit on main with shared files
    std::fs::write(repo.root_path().join("shared.txt"), "original").unwrap();
    std::fs::write(repo.root_path().join("file-a.txt"), "a").unwrap();
    std::fs::write(repo.root_path().join("file-b.txt"), "b").unwrap();
    std::fs::write(repo.root_path().join("file-c.txt"), "c").unwrap();
    std::fs::write(repo.root_path().join("file-d.txt"), "d").unwrap();
    repo.commit("Initial commit");

    // Create feature worktree
    let feature = repo.add_worktree("feature");

    // Make feature diverge from main (ahead) with conflicting change
    std::fs::write(feature.join("shared.txt"), "feature version").unwrap();
    std::fs::write(feature.join("feature.txt"), "feature content").unwrap();
    repo.run_git_in(&feature, &["add", "."]);
    repo.run_git_in(&feature, &["commit", "-m", "Feature work"]);

    // Create a real bare remote so upstream exists, but keep all graph crafting local for determinism
    repo.setup_remote("main");

    // Remember the shared base (Feature work)
    let base_sha = {
        let output = repo
            .git_command()
            .args(["rev-parse", "HEAD"])
            .current_dir(&feature)
            .run()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };

    // Remote-only commit
    std::fs::write(feature.join("remote-file.txt"), "remote content").unwrap();
    repo.git_command()
        .args(["add", "remote-file.txt"])
        .current_dir(&feature)
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Remote commit"])
        .current_dir(&feature)
        .run()
        .unwrap();
    let remote_sha = {
        let output = repo
            .git_command()
            .args(["rev-parse", "HEAD"])
            .current_dir(&feature)
            .run()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };

    // Reset back to base so the remote commit is not in the local branch history
    repo.git_command()
        .args(["reset", "--hard", &base_sha])
        .current_dir(&feature)
        .run()
        .unwrap();

    // Local-only commit (divergence on the local side)
    std::fs::write(feature.join("local-file.txt"), "local content").unwrap();
    repo.git_command()
        .args(["add", "local-file.txt"])
        .current_dir(&feature)
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Local commit"])
        .current_dir(&feature)
        .run()
        .unwrap();

    // Wire up upstream tracking deterministically: point origin/feature at the remote-only commit
    repo.git_command()
        .args(["update-ref", "refs/remotes/origin/feature", &remote_sha])
        .current_dir(&feature)
        .run()
        .unwrap();
    repo.git_command()
        .args(["branch", "--set-upstream-to=origin/feature", "feature"])
        .current_dir(&feature)
        .run()
        .unwrap();

    // Make main advance with conflicting change (so feature is behind with conflicts)
    std::fs::write(repo.root_path().join("shared.txt"), "main version").unwrap();
    std::fs::write(repo.root_path().join("main2.txt"), "more main").unwrap();
    repo.run_git(&["add", "."]);
    repo.run_git(&["commit", "-m", "Main advances"]);

    // Add all five kinds of working tree change (without rebase, so we keep divergence)
    // 1. Untracked (?)
    std::fs::write(feature.join("untracked.txt"), "untracked").unwrap();

    // 2. Modified (!)
    std::fs::write(feature.join("feature.txt"), "modified").unwrap();

    // 3. Staged (+)
    std::fs::write(feature.join("new-staged.txt"), "staged content").unwrap();
    repo.run_git_in(&feature, &["add", "new-staged.txt"]);

    // 4. Renamed (JSON only)
    repo.run_git_in(&feature, &["mv", "file-c.txt", "renamed-c.txt"]);

    // 5. Deleted (JSON only)
    repo.run_git_in(&feature, &["rm", "file-d.txt"]);

    // Lock the worktree (⊞)
    repo.run_git(&["worktree", "lock", feature.to_str().unwrap()]);

    // Set user marker emoji (🤖)
    repo.set_marker("feature", "🤖");

    // Result should show: +!?⊞✗⇅🤖
    assert_cmd_snapshot!("maximum_status_symbols", {
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--full");
        cmd
    });
}

///
/// This specifically tests the WorkingTreeConflicts task which:
/// 1. Uses a temp index plus `git write-tree` to snapshot tracked changes
/// 2. Runs merge-tree against the default branch to detect conflicts
///
/// Both kinds of conflicts are checked in both `wt list` and `wt list --full`:
/// - Commit-level: HEAD conflicts with main
/// - Working tree: uncommitted changes conflict with main
#[rstest]
fn test_list_working_tree_conflicts(mut repo: TestRepo) {
    // Create initial commit with a shared file
    std::fs::write(repo.root_path().join("shared.txt"), "original content").unwrap();
    repo.commit("Initial commit");

    // Create feature worktree - at this point feature and main are identical
    let feature = repo.add_worktree("feature");

    // Advance main with a change to the shared file
    std::fs::write(repo.root_path().join("shared.txt"), "main's version").unwrap();
    repo.commit("Main changes shared.txt");

    // Feature's HEAD is still at the original commit - no commit-level conflict
    // because feature hasn't committed anything that conflicts

    // Now add uncommitted changes to feature that would conflict with main
    std::fs::write(feature.join("shared.txt"), "feature's uncommitted version").unwrap();

    // Without --full: WorkingTreeConflicts runs and detects the uncommitted conflict.
    assert_cmd_snapshot!(
        "working_tree_conflicts_without_full",
        list_snapshots::command(&repo, repo.root_path())
    );

    // With --full: same conflict detection, plus the wide status column and extra
    // post-skeleton tasks that non-full mode skips.
    assert_cmd_snapshot!("working_tree_conflicts_with_full", {
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--full");
        cmd
    });
}

/// A tracked file modified outside the sparse-checkout definition must still
/// participate in the working-tree conflict result.
#[rstest]
fn test_list_working_tree_conflicts_cross_sparse_checkout_boundary(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 2\n");

    std::fs::create_dir_all(repo.root_path().join("visible")).unwrap();
    std::fs::create_dir_all(repo.root_path().join("hidden")).unwrap();
    std::fs::write(repo.root_path().join("visible/shared.txt"), "base\n").unwrap();
    std::fs::write(repo.root_path().join("hidden/tracked.txt"), "base\n").unwrap();
    repo.run_git(&["add", "."]);
    repo.commit("Add sparse fixture");

    let feature = repo.add_worktree("feature");
    std::fs::write(repo.root_path().join("hidden/tracked.txt"), "main\n").unwrap();
    repo.commit("Change hidden file on main");

    repo.run_git_in(&feature, &["sparse-checkout", "init", "--cone"]);
    repo.run_git_in(&feature, &["sparse-checkout", "set", "visible"]);
    std::fs::create_dir_all(feature.join("hidden")).unwrap();
    std::fs::write(feature.join("hidden/tracked.txt"), "feature\n").unwrap();

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt list should succeed; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let feature = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["branch"] == "feature")
        .expect("feature row");
    assert_eq!(feature["default_branch"]["merge_conflicts"], true);
}

/// A staged deletion can leave the temporary index empty. The conflict probe
/// must still write that empty tree and detect a modify/delete conflict.
#[rstest]
fn test_list_working_tree_conflicts_with_staged_deletion_of_all_files(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 2\n");
    std::fs::write(repo.root_path().join("shared.txt"), "base\n").unwrap();
    repo.commit("Initial commit");
    let feature_path = repo.add_worktree("feature");

    repo.run_git_in(&feature_path, &["rm", "shared.txt"]);
    std::fs::write(repo.root_path().join("shared.txt"), "main\n").unwrap();
    repo.commit("Change on main");

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt list should succeed; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let feature = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["branch"] == "feature")
        .expect("feature row");
    assert_eq!(feature["default_branch"]["merge_conflicts"], true);
}

/// Untracked paths stay visible as changes but do not participate in the
/// advisory merge-conflict estimate.
#[rstest]
fn test_list_ignores_untracked_paths_for_conflict_estimate(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 2\n");
    repo.commit("Initial commit");
    let feature_path = repo.add_worktree("feature");

    std::fs::write(repo.root_path().join("collision.txt"), "main\n").unwrap();
    repo.run_git(&["add", "collision.txt"]);
    repo.run_git(&["commit", "-m", "Add collision path"]);
    std::fs::write(feature_path.join("collision.txt"), "untracked\n").unwrap();

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt list should succeed; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let feature = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["branch"] == "feature")
        .expect("feature row");
    assert_eq!(feature["worktree"]["changes"]["untracked"], true);
    assert_eq!(feature["default_branch"]["merge_conflicts"], false);
}

/// `@±` describes the whole working tree in every list mode. A move whose
/// destination is still untracked changes no lines, while an unrelated new file
/// contributes its added lines.
#[rstest]
fn test_list_counts_untracked_files_and_move_deltas_by_default(repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 2\n");
    let source = (1..=100)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(repo.root_path().join("source.txt"), format!("{source}\n")).unwrap();
    repo.run_git(&["add", "source.txt"]);
    repo.run_git(&["commit", "-m", "Add source"]);

    std::fs::create_dir(repo.root_path().join("moved")).unwrap();
    std::fs::rename(
        repo.root_path().join("source.txt"),
        repo.root_path().join("moved/source.txt"),
    )
    .unwrap();
    std::fs::write(repo.root_path().join("new.txt"), "one\ntwo\n").unwrap();

    for args in [
        &["list", "--format=json"][..],
        &["list", "--full", "--format=json"][..],
    ] {
        let output = repo
            .wt_command()
            .args(args)
            .current_dir(repo.root_path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{} should succeed; stderr:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );

        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let main = json["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["branch"] == "main")
            .expect("main row");
        assert_eq!(
            main["worktree"]["changes"]["diff"],
            serde_json::json!({ "added": 2, "deleted": 0 }),
            "entry: {main}"
        );
    }
}

/// Ignoring untracked paths must still fall back to the committed conflict
/// probe rather than treating an untracked-only worktree as conflict-free.
#[rstest]
fn test_list_untracked_only_preserves_committed_conflict(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 2\n");
    std::fs::write(repo.root_path().join("shared.txt"), "base\n").unwrap();
    repo.commit("Initial commit");
    let feature_path = repo.add_worktree("feature");

    std::fs::write(feature_path.join("shared.txt"), "feature\n").unwrap();
    repo.run_git_in(&feature_path, &["add", "shared.txt"]);
    repo.run_git_in(&feature_path, &["commit", "-m", "Change on feature"]);
    std::fs::write(repo.root_path().join("shared.txt"), "main\n").unwrap();
    repo.commit("Change on main");
    std::fs::write(feature_path.join("artifact.bin"), "untracked\n").unwrap();

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt list should succeed; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let feature = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["branch"] == "feature")
        .expect("feature row");
    assert_eq!(feature["worktree"]["changes"]["untracked"], true);
    assert_eq!(feature["default_branch"]["merge_conflicts"], true);
}

/// Every object produced by an observational merge probe is process-scoped,
/// including blobs and trees for changing tracked worktree content.
#[rstest]
fn test_list_does_not_persist_observation_objects(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 2\n");
    repo.commit("Initial commit");
    let feature_path = repo.add_worktree("feature");
    repo.commit("Main diverges");

    let before = repo.git_output(&["count-objects", "-v"]);
    std::fs::write(feature_path.join("file.txt"), "feature\n").unwrap();
    std::fs::write(feature_path.join("artifact.bin"), "untracked\n").unwrap();

    for args in [
        &["list", "--format=json"][..],
        &["list", "statusline", "--format=json"][..],
    ] {
        let output = repo
            .wt_command()
            .args(args)
            .current_dir(&feature_path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{} should succeed; stderr:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    assert_eq!(
        repo.git_output(&["count-objects", "-v"]),
        before,
        "observational probes must leave the real object database unchanged"
    );
}

/// A broken system temporary-directory setting must not prevent either list
/// entry point from rendering, nor fail a task. Probe objects fall back to a
/// temporary directory in Git's metadata and still disappear when the command
/// exits. The untracked file makes the working-tree diff pass paths on stdin.
#[cfg(unix)]
#[rstest]
fn test_list_survives_unavailable_system_temp_directory(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 2\n");
    repo.commit("Initial commit");
    let feature_path = repo.add_worktree("feature");
    repo.commit("Main diverges");
    std::fs::write(feature_path.join("file.txt"), "feature\n").unwrap();
    std::fs::write(feature_path.join("untracked.txt"), "untracked\n").unwrap();

    let before = repo.git_output(&["count-objects", "-v"]);
    let missing_temp = repo.root_path().join("missing-temp");
    assert!(!missing_temp.exists());
    for args in [
        &["list", "--format=json"][..],
        &["list", "statusline", "--format=json"][..],
    ] {
        let output = repo
            .wt_command()
            .args(args)
            .current_dir(&feature_path)
            .env("TMPDIR", &missing_temp)
            .output()
            .unwrap();
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{} should fall back from an unavailable TMPDIR; stderr:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    assert_eq!(
        repo.git_output(&["count-objects", "-v"]),
        before,
        "fallback probe objects must not enter the real object database"
    );
}

///
/// Even with --full, if the working tree is clean, we skip the working-tree check
/// and just use the commit-level conflict detection.
#[rstest]
fn test_list_full_clean_working_tree_uses_commit_conflicts(mut repo: TestRepo) {
    // Create initial commit with a shared file
    std::fs::write(repo.root_path().join("shared.txt"), "original content").unwrap();
    repo.commit("Initial commit");

    // Create feature worktree
    let feature = repo.add_worktree("feature");

    // Make a conflicting commit on feature (different change to shared.txt)
    std::fs::write(feature.join("shared.txt"), "feature's committed version").unwrap();
    repo.run_git_in(&feature, &["add", "."]);
    repo.run_git_in(&feature, &["commit", "-m", "Feature changes shared.txt"]);

    // Advance main with a different change to the shared file
    std::fs::write(repo.root_path().join("shared.txt"), "main's version").unwrap();
    repo.commit("Main changes shared.txt");

    // Feature has a committed conflict, working tree is clean
    // Both with and without --full should show the conflict symbol
    assert_cmd_snapshot!(
        "commit_conflicts_without_full",
        list_snapshots::command(&repo, repo.root_path())
    );
    assert_cmd_snapshot!("commit_conflicts_with_full", {
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--full");
        cmd
    });
}

#[rstest]
fn test_list_warns_when_default_branch_missing_worktree(repo: TestRepo) {
    // Move primary worktree off the default branch so no worktree holds it
    repo.switch_primary_to("develop");

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

///
/// Corrupts a branch ref to point to a non-existent commit, which causes
/// ahead_behind and other git operations to fail. Verifies the warning
/// message appears after the table.
///
/// The dummy SHA is `…001` (non-null) on purpose: a NULL_OID branch ref
/// reads as an unborn worktree and is handled by the commit-task skip path
/// (no warning, by design — see #2936). A non-null invalid SHA still flows
/// through the regular task path and surfaces the warning this test
/// validates.
#[rstest]
fn test_list_shows_warning_on_git_error(mut repo: TestRepo) {
    repo.add_worktree("feature");

    // Corrupt the feature branch ref to point to a non-existent commit.
    // Branch refs are stored in the main repo's .git/refs/heads, not the worktree.
    let git_dir = repo.root_path().join(".git");
    let ref_path = git_dir.join("refs/heads/feature");

    // Non-null invalid SHA so the worktree is not treated as unborn.
    std::fs::write(&ref_path, "0000000000000000000000000000000000000001\n").unwrap();

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

///
/// Corrupts a detached worktree's HEAD file to a non-null but unresolvable
/// SHA. `commit_details_many` omits the absent object rather than failing
/// the batch, so the other rows keep their Commit, Age and Message, and a
/// warning names the missing commit (#4851).
#[rstest]
fn test_list_warns_when_head_commit_missing(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature");

    // Detach the worktree's HEAD and rewrite its HEAD file to a non-null but
    // unresolvable SHA. `git worktree list --porcelain` happily reports the
    // invalid SHA, which flows into the commit-details batch. Delete the
    // branch ref so `for-each-ref refs/heads/` (branch inventory scan) doesn't
    // choke on the now-dangling branch.
    repo.run_git_in(&worktree_path, &["checkout", "--detach"]);
    repo.run_git(&["branch", "-D", "feature"]);
    let worktree_dir_name = worktree_path.file_name().unwrap().to_str().unwrap();
    let head_path = repo
        .root_path()
        .join(".git/worktrees")
        .join(worktree_dir_name)
        .join("HEAD");
    std::fs::write(&head_path, "0000000000000000000000000000000000000001\n").unwrap();

    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

///
/// Creates a true orphan branch using `git checkout --orphan` which has no merge base
/// with main. Verifies no error warning appears and the branch shows as unmerged.
#[rstest]
fn test_list_handles_orphan_branch(repo: TestRepo) {
    // Create an orphan branch (no common ancestor with main)
    repo.git_command()
        .args(["checkout", "--orphan", "assets"])
        .run()
        .unwrap();

    // Clear working tree and create new content
    repo.git_command().args(["rm", "-rf", "."]).run().unwrap();
    std::fs::write(repo.root_path().join("asset.txt"), "asset content\n").unwrap();
    repo.git_command().args(["add", "."]).run().unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add asset"])
        .run()
        .unwrap();

    // Go back to main
    repo.git_command().args(["checkout", "main"]).run().unwrap();

    // Verify no merge base exists (this confirms we have a true orphan branch)
    let output = repo
        .git_command()
        .args(["merge-base", "main", "assets"])
        .run()
        .unwrap();
    assert!(
        !output.status.success(),
        "Expected no merge base for orphan branch"
    );

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--branches");
        cmd
    });
}

///
/// When a worktree directory is deleted but git still knows about it, the worktree
/// is marked as "prunable". We should skip git operations for these worktrees
/// rather than showing confusing "Failed to execute" errors.
#[rstest]
fn test_list_skips_operations_for_prunable_worktrees(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature");

    // Delete the worktree directory (making it prunable)
    std::fs::remove_dir_all(&worktree_path).unwrap();

    // Verify git sees it as prunable
    let output = repo
        .git_command()
        .args(["worktree", "list", "--porcelain"])
        .run()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("prunable"),
        "Expected worktree to be prunable after deleting directory"
    );

    // wt list should show the prunable worktree with ⊟ symbol but NO error warnings
    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

/// Tests that wt list works correctly when the configured default branch doesn't exist.
///
/// When a user sets `wt config state default-branch set develop` but the `develop`
/// branch doesn't exist locally, `wt list` degrades gracefully — columns needing
/// default branch show empty cells rather than failing with git errors.
///
/// With `--branches`, the opportunistic stale-default check surfaces a
/// warning using the already-enumerated branch set (no extra fork). Plain
/// `wt list` (worktrees only) does not have the full branch set and so does
/// not emit the warning — the user sees a clearer `StaleDefaultBranch`
/// error the moment they run a default-branch-consuming command.
#[rstest]
fn test_list_with_nonexistent_default_branch(repo: TestRepo) {
    // Set default branch to a non-existent branch
    repo.run_git(&["config", "worktrunk.default-branch", "nonexistent"]);

    // wt list should degrade gracefully (empty columns for main-related data)
    // when configured default branch doesn't exist locally
    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

/// Tests that wt list --full works correctly when the configured default branch doesn't exist.
///
/// The --full flag enables expensive tasks like BranchDiff.
/// These should also degrade gracefully when default_branch is None.
#[rstest]
fn test_list_full_with_nonexistent_default_branch(repo: TestRepo) {
    // Set default branch to a non-existent branch
    repo.run_git(&["config", "worktrunk.default-branch", "nonexistent"]);

    // wt list --full should also work, with expensive tasks returning defaults
    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--full");
        cmd
    });
}

/// With `--branches`, `wt list` emits the stale-default-branch warning via
/// the already-enumerated branch set — no extra fork.
#[rstest]
fn test_list_branches_with_nonexistent_default_branch(repo: TestRepo) {
    repo.run_git(&["config", "worktrunk.default-branch", "nonexistent"]);

    assert_cmd_snapshot!({
        let mut cmd = list_snapshots::command(&repo, repo.root_path());
        cmd.arg("--branches");
        cmd
    });
}

/// A repo whose branch inventory is empty still drops an unresolvable default
/// branch, even though it raises no warning about it.
///
/// The two are separate decisions. `wt list` stays quiet here because an empty
/// inventory is as likely to be a repo with no commits — nothing was deleted,
/// and `wt config state default-branch clear` would only be re-inferred on the
/// next run. But the persisted value still names no branch, so the tasks that
/// resolve against it (ahead/behind, branch diff, merge-conflict check) must
/// not be handed it: each would fail with `fatal: Needed a single revision`,
/// and the run would end in a "3 tasks failed" block.
///
/// Detaching HEAD and deleting the only branch is the shape that reaches this
/// with a row still on the table; the bare-no-commits repo has no rows, so
/// nothing downstream fires there.
#[rstest]
fn test_list_detached_with_no_branches_drops_stale_default() {
    let repo = TestRepo::with_initial_commit();
    repo.run_git(&["config", "worktrunk.default-branch", "main"]);
    repo.run_git(&["checkout", "--detach"]);
    repo.run_git(&["branch", "-D", "main"]);

    let output = list_snapshots::command(&repo, repo.root_path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "wt list should succeed; stderr: {stderr}"
    );
    assert!(
        !stderr.contains("tasks failed"),
        "the dropped default must keep every task off the missing branch; got: {stderr:?}"
    );
    assert!(
        !stderr.contains("does not exist locally"),
        "an empty branch inventory reports nothing; got: {stderr:?}"
    );
}

/// Tests that the current worktree indicator (@) is correct for nested worktrees.
///
/// When worktrees are placed inside other worktrees (e.g., `.worktrees/` layout),
/// the current detection must use git rev-parse --show-toplevel to correctly identify
/// which worktree contains the cwd, rather than prefix matching which would match
/// the parent worktree first.
///
/// Regression test for: prefix matching with starts_with would incorrectly match
/// the main worktree when running from a nested worktree.
#[rstest]
fn test_list_nested_worktree_current_indicator(mut repo: TestRepo) {
    // Create a worktree nested inside the main repo (like .worktrees/ layout)
    let nested_path = repo.root_path().join(".worktrees").join("feature");
    let nested_worktree = repo.add_worktree_at_path("feature", &nested_path);

    // Run wt list from inside the nested worktree
    // The @ indicator should appear on "feature", not on "main"
    assert_cmd_snapshot!(list_snapshots::command(&repo, &nested_worktree));
}

/// Tests JSON output for nested worktrees shows is_current on the correct worktree.
#[rstest]
fn test_list_nested_worktree_json_is_current(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");

    // Create a worktree nested inside the main repo
    let nested_path = repo.root_path().join(".worktrees").join("feature");
    let nested_worktree = repo.add_worktree_at_path("feature", &nested_path);

    // Run wt list --format=json from inside the nested worktree
    let output = repo
        .wt_command()
        .current_dir(&nested_worktree)
        .args(["list", "--format=json"])
        .output()
        .unwrap();

    let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();

    // Find the worktree entries
    let main_wt = json.iter().find(|w| w["branch"] == "main").unwrap();
    let feature_wt = json.iter().find(|w| w["branch"] == "feature").unwrap();

    // feature should be current, main should not
    assert_eq!(
        feature_wt["is_current"], true,
        "Nested worktree 'feature' should be marked as current"
    );
    assert_eq!(
        main_wt["is_current"], false,
        "Parent worktree 'main' should NOT be marked as current"
    );
}

/// Tests that `wt list` handles a freshly `git init`-ed repo with no commits.
///
/// Empty repos have the null OID for HEAD and no branches. Without proper handling,
/// this causes task failures (git operations on null OID), garbage data (00000000, 56y),
/// and spurious "default branch does not exist locally" warnings.
#[test]
fn test_list_empty_repo() {
    let repo = TestRepo::empty();
    let _settings_guard =
        setup_snapshot_settings_for_paths(repo.root_path(), &repo.worktrees).bind_to_scope();
    // Pre-set default branch so the unborn-HEAD case has something to resolve to
    repo.run_git(&["config", "worktrunk.default-branch", "main"]);
    // Should show the branch with empty commit columns and no errors
    assert_cmd_snapshot!(list_snapshots::command(&repo, repo.root_path()));
}

/// Tests JSON output for an empty repo (no commits).
#[test]
fn test_list_empty_repo_json() {
    let repo = TestRepo::empty();
    repo.write_test_config("[list]\njson-schema = 1\n");
    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "wt list --format=json should succeed"
    );
    let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json.len(), 1, "Should have one worktree entry");

    let item = &json[0];
    assert_eq!(item["branch"], "main");
    assert_eq!(item["commit"]["sha"], "");
    assert_eq!(item["commit"]["short_sha"], "");
}

/// Regression for #2936: a linked worktree on an unborn branch (`git worktree
/// add --orphan`) reports `HEAD 0000…` in `worktree list --porcelain`. The
/// working-tree-diff and working-tree-conflicts tasks both reference HEAD /
/// the null OID and fail with `fatal: ambiguous argument 'HEAD'` and
/// `fatal: 0000… is not a valid object`. Adding untracked content to the
/// orphan worktree forces both code paths to run.
#[rstest]
fn test_list_unborn_worktree_no_task_failures(repo: TestRepo) {
    repo.commit("initial");

    let orphan_path = repo.root_path().parent().unwrap().join("repo.orphan");
    let out = repo
        .git_command()
        .args([
            "worktree",
            "add",
            "--orphan",
            "-b",
            "orphan",
            orphan_path.to_str().unwrap(),
        ])
        .run()
        .unwrap();
    assert!(
        out.status.success(),
        "git worktree add --orphan failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // Untracked content forces the working-tree diff task to inspect the unborn tree.
    std::fs::write(orphan_path.join("untracked.txt"), "content\n").unwrap();

    let output = repo
        .wt_command()
        .args(["list"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("working-tree diff") && !stderr.contains("working-tree conflict check"),
        "wt list should not surface working-tree task failures for unborn worktrees, got stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("ambiguous argument 'HEAD'")
            && !stderr.contains("0000000000000000000000000000000000000000"),
        "wt list should not run HEAD/null-OID commands against unborn worktrees, got stderr:\n{stderr}"
    );
    assert!(
        output.status.success(),
        "wt list should succeed; stderr:\n{stderr}"
    );
}

/// The unborn-worktree handling above, in a SHA-256 repository, where git
/// reports the unborn HEAD as 64 zeros rather than the SHA-1 null OID.
#[test]
fn test_list_unborn_worktree_in_sha256_repo() {
    let repo = TestRepo::init_repo(&[
        "init",
        "--quiet",
        "--initial-branch=main",
        "--object-format=sha256",
    ]);
    repo.commit("initial");
    let orphan_path = repo.root_path().parent().unwrap().join("repo.orphan");
    repo.run_git(&[
        "worktree",
        "add",
        "--orphan",
        "-b",
        "orphan",
        orphan_path.to_str().unwrap(),
    ]);
    std::fs::write(orphan_path.join("untracked.txt"), "content\n").unwrap();

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "wt list failed; stderr:\n{stderr}");
    assert!(
        stderr.is_empty(),
        "wt list should not run commands against the null OID; stderr:\n{stderr}"
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let orphan = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["branch"] == "orphan")
        .expect("orphan row");
    assert!(
        orphan["head"].is_null(),
        "unborn HEAD has no commit: {orphan}"
    );
}

/// A corrupt (present but unreadable) commit object still fails the whole
/// `git log --no-walk` batch — `--ignore-missing` only skips absent objects —
/// so `wt list` reports the batch failure instead of leaving every row's
/// commit cells empty without explanation.
#[rstest]
fn test_list_warns_when_commit_details_batch_fails(repo: TestRepo) {
    repo.commit("first");
    // A commit only the detached worktree reaches, so corrupting its loose
    // object leaves the main worktree's history intact.
    let tree = repo.git_output(&["rev-parse", "HEAD^{tree}"]);
    let orphan = repo.git_output(&["commit-tree", &tree, "-m", "detached only"]);
    let wt_path = repo.root_path().parent().unwrap().join("repo.corrupt");
    repo.run_git(&[
        "worktree",
        "add",
        "--detach",
        wt_path.to_str().unwrap(),
        &orphan,
    ]);
    let object = repo
        .root_path()
        .join(".git/objects")
        .join(&orphan[..2])
        .join(&orphan[2..]);
    let mut perms = std::fs::metadata(&object).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(&object, perms).unwrap();
    std::fs::write(&object, "garbage").unwrap();

    let output = repo
        .wt_command()
        .args(["list"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Failed to batch-fetch commit details"),
        "a corrupt object should surface as a batch failure, got stderr:\n{stderr}"
    );
}

/// Regression for #4851: one worktree whose HEAD names an absent object used
/// to fail the single `git log --no-walk` commit-details batch, blanking the
/// Commit, Age and Message of every row. Only the broken row loses them now,
/// with a warning naming its SHA, and its JSON `short_sha` is null.
#[rstest]
fn test_list_missing_head_object_keeps_other_rows_details(mut repo: TestRepo) {
    repo.commit("first");
    repo.add_worktree("healthy");
    let bad_path = repo.root_path().parent().unwrap().join("repo.bad");
    let out = repo
        .git_command()
        .args(["worktree", "add", "--detach", bad_path.to_str().unwrap()])
        .run()
        .unwrap();
    assert!(out.status.success(), "git worktree add --detach failed");
    let bogus = "1234567890123456789012345678901234567890";
    let dot_git = std::fs::read_to_string(bad_path.join(".git")).unwrap();
    let bad_gitdir = std::path::PathBuf::from(
        dot_git
            .trim()
            .strip_prefix("gitdir: ")
            .expect("worktree .git points at a gitdir")
            .trim(),
    );
    std::fs::write(bad_gitdir.join("HEAD"), format!("{bogus}\n")).unwrap();

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("Failed to batch-fetch commit details"),
        "one missing object must not fail the whole batch, got stderr:\n{stderr}"
    );
    assert!(
        stderr.contains(bogus) && stderr.contains("not found in repository"),
        "the broken row's missing commit should be named, got stderr:\n{stderr}"
    );

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json["items"].as_array().expect("items array");
    assert!(
        items.iter().any(|item| item["head"]["sha"] == bogus),
        "broken row should be listed: {json}"
    );
    for item in items {
        let head = &item["head"];
        if head["sha"] == bogus {
            assert!(head["short_sha"].is_null(), "broken row: {head}");
            assert!(head["subject"].is_null(), "broken row: {head}");
        } else {
            assert!(head["short_sha"].is_string(), "healthy row: {head}");
            assert!(head["subject"].is_string(), "healthy row: {head}");
        }
    }
}

/// Regression: the `wt list` integration column ORs over local AND upstream,
/// matching `Repository::integration_reason`. A branch whose content lives in
/// LOCAL `main` (via a merge commit) must still render as integrated when
/// `main` and `origin/main` have diverged — symmetric to the merged-on-remote
/// case covered by `test_list_integrated_when_squash_merged_on_remote_with_local_diverged`
/// below. Mirrors `test_remove_merged_locally_when_upstream_diverged` in
/// `remove.rs`.
///
/// Uses `--no-ff` so the feature ref's HEAD differs from `main`'s HEAD: the
/// `IsAncestor` parallel task is the load-bearing signal here, exercising the
/// OR-over-targets fix. A `--ff-only` merge would collapse to "same commit"
/// (`MainState::Empty`), which already worked because counts are computed
/// against the default branch directly.
#[rstest]
fn test_list_integrated_when_merged_locally_with_upstream_diverged(
    #[from(repo_with_remote)] mut repo: TestRepo,
) {
    repo.write_test_config("[list]\njson-schema = 1\n");

    let remote_path = repo.remote_path().unwrap().to_path_buf();

    // Advance origin/main with a remote-only commit so local and upstream diverge.
    let github_sim = repo.home_path().join("github-sim-list-local-merge");
    repo.run_git_in(
        repo.home_path(),
        &[
            "clone",
            remote_path.to_str().unwrap(),
            "github-sim-list-local-merge",
        ],
    );
    std::fs::write(github_sim.join("remote-only.txt"), "remote only").unwrap();
    repo.run_git_in(&github_sim, &["add", "remote-only.txt"]);
    repo.run_git_in(&github_sim, &["commit", "-m", "Remote-only main commit"]);
    repo.run_git_in(&github_sim, &["push", "origin", "main"]);

    // Merge a feature into local main with --no-ff so feature HEAD is an
    // ancestor of (but not equal to) main HEAD.
    repo.add_worktree("feature-list-local");
    let feature_path = repo.worktree_path("feature-list-local");
    std::fs::write(feature_path.join("feature.txt"), "feature").unwrap();
    repo.run_git_in(feature_path, &["add", "feature.txt"]);
    repo.run_git_in(feature_path, &["commit", "-m", "Add feature"]);
    repo.run_git(&[
        "merge",
        "--no-ff",
        "-m",
        "Merge feature",
        "feature-list-local",
    ]);

    repo.run_git(&["fetch", "origin"]);

    let local_main = repo.git_output(&["rev-parse", "main"]);
    let origin_main = repo.git_output(&["rev-parse", "origin/main"]);
    assert_ne!(
        local_main, origin_main,
        "main and origin/main should differ"
    );
    assert!(
        !repo
            .git_command()
            .args(["merge-base", "--is-ancestor", "main", "origin/main"])
            .run()
            .unwrap()
            .status
            .success(),
        "local main must not be an ancestor of origin/main",
    );
    assert!(
        !repo
            .git_command()
            .args(["merge-base", "--is-ancestor", "origin/main", "main"])
            .run()
            .unwrap()
            .status
            .success(),
        "origin/main must not be an ancestor of local main",
    );

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "wt list should succeed");

    let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let feature = json
        .iter()
        .find(|w| w["branch"] == "feature-list-local")
        .expect("feature-list-local should appear in wt list output");

    assert_eq!(
        feature["main_state"], "integrated",
        "main_state must be \"integrated\" when local main contains the feature \
         even though origin/main has diverged — instead got entry: {feature}"
    );
    assert!(
        !feature["integration_reason"].is_null(),
        "integration_reason must be set — instead got entry: {feature}"
    );
}

/// Regression companion to the test above: branch squash-merged on
/// `origin/main` must still render as integrated when local `main` has its own
/// unique commits (the diverged case where the safety path used to be the
/// only way to spot the merge). Mirrors
/// `test_remove_squash_merged_on_remote_when_local_main_diverged`.
#[rstest]
fn test_list_integrated_when_squash_merged_on_remote_with_local_diverged(
    #[from(repo_with_remote)] repo: TestRepo,
) {
    repo.write_test_config("[list]\njson-schema = 1\n");

    let remote_path = repo.remote_path().unwrap().to_path_buf();

    // Build, push, and remote-squash-merge a feature branch.
    repo.run_git(&["checkout", "-b", "feature-list-remote-squash"]);
    std::fs::write(repo.root_path().join("feature-remote.txt"), "initial").unwrap();
    repo.run_git(&["add", "feature-remote.txt"]);
    repo.run_git(&["commit", "-m", "Add feature"]);
    std::fs::write(repo.root_path().join("feature-remote.txt"), "final").unwrap();
    repo.run_git(&["add", "feature-remote.txt"]);
    repo.run_git(&["commit", "-m", "Finalize feature"]);
    repo.run_git(&["push", "-u", "origin", "feature-list-remote-squash"]);
    repo.run_git(&["checkout", "main"]);

    let github_sim = repo.home_path().join("github-sim-list-remote-squash");
    repo.run_git_in(
        repo.home_path(),
        &[
            "clone",
            remote_path.to_str().unwrap(),
            "github-sim-list-remote-squash",
        ],
    );
    repo.run_git_in(
        &github_sim,
        &["merge", "--squash", "origin/feature-list-remote-squash"],
    );
    repo.run_git_in(&github_sim, &["commit", "-m", "Add feature (#1)"]);
    repo.run_git_in(&github_sim, &["push", "origin", "main"]);

    // Fetch the remote squash; then advance local main with a unique commit so
    // local and upstream diverge.
    repo.run_git(&["fetch", "origin"]);
    std::fs::write(repo.root_path().join("local-only.txt"), "local only").unwrap();
    repo.run_git(&["add", "local-only.txt"]);
    repo.run_git(&["commit", "-m", "Local-only main commit"]);

    let local_main = repo.git_output(&["rev-parse", "main"]);
    let origin_main = repo.git_output(&["rev-parse", "origin/main"]);
    assert_ne!(
        local_main, origin_main,
        "local main should diverge from origin/main"
    );

    let output = repo
        .wt_command()
        .args(["list", "--branches", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "wt list should succeed");

    let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let feature = json
        .iter()
        .find(|w| w["branch"] == "feature-list-remote-squash")
        .expect("feature-list-remote-squash should appear in wt list output");

    assert!(
        !feature["integration_reason"].is_null(),
        "integration_reason must be set for a remotely-squash-merged branch even when \
         local main has diverged — instead got entry: {feature}"
    );
    assert_eq!(
        feature["main_state"], "integrated",
        "main_state must be \"integrated\" — instead got entry: {feature}"
    );
}

/// `^…±` measures what merging would add, so a squash-merged branch reports
/// no changes — agreeing with the `⊂` beside it — even after the default
/// branch moves on. The three-dot diff from the merge-base (which a squash
/// merge doesn't move) would report the branch's full `+2`. A branch that
/// hasn't been merged still reports its own additions. (#3842)
#[rstest]
fn test_list_branch_diff_is_empty_for_squash_merged_branch(repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");

    std::fs::write(repo.root_path().join("f.txt"), "a\nb\nc\n").unwrap();
    std::fs::write(repo.root_path().join("other.txt"), "x\n").unwrap();
    repo.run_git(&["add", "-A"]);
    repo.run_git(&["commit", "-m", "base"]);

    repo.run_git(&["checkout", "-b", "squashed"]);
    std::fs::write(repo.root_path().join("f.txt"), "a\nb\nc\nd\ne\n").unwrap();
    repo.run_git(&["add", "-A"]);
    repo.run_git(&["commit", "-m", "squashed adds lines"]);
    repo.run_git(&["checkout", "main"]);
    repo.run_git(&["merge", "--squash", "squashed"]);
    repo.run_git(&["add", "-A"]);
    repo.run_git(&["commit", "-m", "Squash merge squashed"]);
    // Unrelated main work, so the trees no longer match exactly and the
    // integration probe has to go through merge-tree.
    std::fs::write(repo.root_path().join("other.txt"), "x\ny\n").unwrap();
    repo.run_git(&["add", "-A"]);
    repo.run_git(&["commit", "-m", "unrelated main work"]);

    repo.run_git(&["checkout", "-b", "unmerged"]);
    std::fs::write(repo.root_path().join("new.txt"), "1\n2\n3\n").unwrap();
    repo.run_git(&["add", "-A"]);
    repo.run_git(&["commit", "-m", "unmerged adds a file"]);
    repo.run_git(&["checkout", "main"]);

    let output = repo
        .wt_command()
        .args(["list", "--branches", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "wt list should succeed");
    let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let row = |name: &str| {
        json.iter()
            .find(|w| w["branch"] == name)
            .unwrap_or_else(|| panic!("{name} row should be present"))
            .clone()
    };

    let squashed = row("squashed");
    assert_eq!(squashed["main_state"], "integrated", "entry: {squashed}");
    assert_eq!(squashed["main"]["ahead"], 1, "entry: {squashed}");
    assert_eq!(
        squashed["main"]["diff"],
        serde_json::json!({"added": 0, "deleted": 0}),
        "a squash-merged branch would add nothing: {squashed}"
    );

    let unmerged = row("unmerged");
    assert_eq!(
        unmerged["main"]["diff"],
        serde_json::json!({"added": 3, "deleted": 0}),
        "entry: {unmerged}"
    );
}

/// A rebase-merged branch reports `patch_id_match` once main edits a file the
/// branch added (merge-tree conflicts, and no single main commit holds the
/// branch's whole diff).
#[rstest]
fn test_list_json_rebase_merged_reports_patch_id_match(repo: TestRepo) {
    let root = repo.root_path().to_path_buf();
    repo.run_git(&["checkout", "-b", "feature-list-rebased"]);
    for file in ["a.txt", "b.txt"] {
        repo.commit_in_worktree(&root, file, "feature\n", &format!("Add {file}"));
    }
    repo.run_git(&["checkout", "main"]);
    repo.commit_in_worktree(&root, "other.txt", "other work\n", "Other work");
    repo.run_git(&["cherry-pick", "main..feature-list-rebased"]);
    repo.commit_in_worktree(
        &root,
        "a.txt",
        "feature\nmore on main\n",
        "Advance same file on main",
    );

    let output = repo
        .wt_command()
        .args(["list", "--branches", "--format=json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "wt list should succeed");

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let feature = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["branch"] == "feature-list-rebased")
        .expect("feature-list-rebased should appear in wt list output");
    assert_eq!(
        feature["default_branch"]["integration"]["reason"], "patch_id_match",
        "entry: {feature}"
    );
    assert_eq!(
        feature["display"]["state"], "integrated",
        "entry: {feature}"
    );
}

/// Regression: `wt list` against a worktree whose `<gitdir>/index` file is
/// absent must not surface `working-tree-conflicts (Failed to copy index
/// file)`. A missing index is semantically empty (nothing staged), so the
/// conflict probe should compute against the working tree as if the real
/// index were empty.
#[rstest]
fn test_list_tolerates_missing_index(mut repo: TestRepo) {
    std::fs::write(repo.root_path().join("shared.txt"), "original").unwrap();
    repo.commit("Initial commit");

    let feature = repo.add_worktree("feature");

    // Dirty the worktree so the working-tree conflict task exercises the temp-index path.
    std::fs::write(feature.join("shared.txt"), "feature changes").unwrap();
    std::fs::write(feature.join("untracked.txt"), "extra\n").unwrap();

    // Delete the worktree's index file — the state the dispatching session
    // observed across 37 of 38 user worktrees. The linked worktree's gitdir
    // is recorded in its `.git` pointer file (`gitdir: <abs path>`).
    let dot_git = std::fs::read_to_string(feature.join(".git")).unwrap();
    let feature_gitdir = std::path::PathBuf::from(
        dot_git
            .trim()
            .strip_prefix("gitdir: ")
            .expect("worktree .git points at a gitdir")
            .trim(),
    );
    let feature_index = feature_gitdir.join("index");
    std::fs::remove_file(&feature_index).unwrap();
    assert!(
        !feature_index.exists(),
        "precondition: feature index removed"
    );

    let output = repo
        .wt_command()
        .args(["list", "--full"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");

    assert!(
        !combined.contains("Failed to copy index file"),
        "missing index must not surface as a copy error.\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !combined.contains("working-tree conflict check ("),
        "missing index must not produce a working-tree conflict task error.\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !feature_index.exists(),
        "wt list must not resurrect the real index"
    );
}

#[rstest]
#[case::relative(false)]
#[case::absolute(true)]
fn test_list_preserves_inherited_object_directory(
    mut repo: TestRepo,
    #[case] use_absolute_path: bool,
) {
    repo.write_test_config("[list]\njson-schema = 2\n");
    repo.commit("Initial commit");
    repo.add_worktree("feature");
    let feature_sha = repo.git_output(&["rev-parse", "feature"]);

    let objects = repo.root_path().join(".git/objects");
    let external_objects = repo.root_path().join(".git/external-objects");
    std::fs::rename(&objects, &external_objects).unwrap();
    std::fs::create_dir_all(objects.join("info")).unwrap();
    std::fs::create_dir_all(objects.join("pack")).unwrap();

    let object_directory = if use_absolute_path {
        external_objects.to_string_lossy().into_owned()
    } else {
        ".git/external-objects".to_owned()
    };

    let output = repo
        .wt_command()
        .env("GIT_OBJECT_DIRECTORY", object_directory)
        .args(["list", "--format=json"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt list should preserve GIT_OBJECT_DIRECTORY; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let feature = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["branch"] == "feature")
        .expect("feature row");
    assert_eq!(feature["head"]["sha"], feature_sha);
}

#[rstest]
fn test_list_preserves_inherited_object_alternates(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 2\n");
    repo.commit("Initial commit");
    repo.add_worktree_with_commit("feature", "feature.txt", "feature\n", "Add feature");

    let feature_sha = repo.git_output(&["rev-parse", "feature"]);
    let object_path = std::path::Path::new(&feature_sha[..2]).join(&feature_sha[2..]);
    let objects = repo.root_path().join(".git/objects");
    let alternate = repo.home_path().join("alternate-objects");
    std::fs::create_dir_all(alternate.join(object_path.parent().unwrap())).unwrap();
    std::fs::rename(objects.join(&object_path), alternate.join(&object_path)).unwrap();

    let output = repo
        .wt_command()
        .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &alternate)
        .args(["list", "--format=json"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt list should preserve inherited alternates; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let feature = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["branch"] == "feature")
        .expect("feature row");
    assert_eq!(feature["head"]["sha"], feature_sha);
}

/// Recursively strips write permission from a repository's object database and
/// restores the original modes on drop, so a test can exercise the read-only
/// sandbox path without leaving an unremovable directory behind.
#[cfg(unix)]
struct ReadOnlyObjectDirectory {
    modes: Vec<(std::path::PathBuf, u32)>,
}

#[cfg(unix)]
impl ReadOnlyObjectDirectory {
    fn new(repo: &TestRepo) -> Self {
        use std::os::unix::fs::PermissionsExt;

        fn collect_dirs(path: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            out.push(path.to_path_buf());
            for entry in std::fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect_dirs(&path, out);
                }
            }
        }

        let mut dirs = Vec::new();
        collect_dirs(&repo.root_path().join(".git/objects"), &mut dirs);
        let modes = dirs
            .into_iter()
            .map(|path| {
                let original = std::fs::metadata(&path).unwrap().permissions().mode();
                // Keep read + execute (traversal), drop every write bit.
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(original & !0o222))
                    .unwrap();
                (path, original)
            })
            .collect();
        Self { modes }
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyObjectDirectory {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        // Restore deepest-first so a parent is never re-locked before its
        // children are restored.
        for (path, mode) in self.modes.iter().rev() {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode));
        }
    }
}

/// `wt list --full` must keep working when the Git object database is
/// read-only (a managed sandbox). Its merge and conflict probes write
/// ephemeral objects — `merge-tree --write-tree` for the integration diff and
/// `write-tree` against a temp index for the dirty-worktree conflict check —
/// which `Repository::redirect_objects_for_observation` reroutes into a temporary
/// object database. The analysis stays complete instead of erroring with
/// "insufficient permission for adding an object".
#[cfg(unix)]
#[rstest]
fn test_list_full_survives_read_only_object_database(mut repo: TestRepo) {
    // Keep this regression on the schema-1 field vocabulary it asserts below.
    repo.write_test_config("[list]\njson-schema = 1\n");

    // Diverged, cleanly-mergeable topology: `feature` adds one file, `main`
    // adds another. Merging them yields a genuinely new tree, so the
    // integration probe must write an object (unlike a fast-forward).
    let feature =
        repo.add_worktree_with_commit("feature", "feature.txt", "feature\n", "Add feature");
    repo.commit("main diverges");

    // Dirty the feature worktree so the conflict probe takes the temp-index
    // `write-tree` path — the exact command the original report saw fail.
    std::fs::write(feature.join("feature.txt"), "feature edited\n").unwrap();

    // All object-writing setup is done; freeze the object database.
    let _read_only = ReadOnlyObjectDirectory::new(&repo);

    let output = repo
        .wt_command()
        .args(["list", "--full", "--format=json"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "wt list --full must succeed with a read-only object database.\nstderr:\n{stderr}"
    );
    for marker in [
        "insufficient permission",
        "unable to create",
        "Operation not permitted",
        "failed to write",
    ] {
        assert!(
            !stdout.contains(marker) && !stderr.contains(marker),
            "a read-only object database leaked a write error ({marker}).\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    // The merge analysis actually ran (not silently degraded): the integration
    // probe wrote to the temporary store and produced a concrete diverged
    // classification with the would-merge diff.
    let items: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    let feature = items
        .iter()
        .find(|w| w["branch"] == "feature")
        .expect("feature worktree present in list output");
    assert_eq!(feature["main_state"], "diverged", "entry: {feature}");
    assert_eq!(feature["main"]["ahead"], 1, "entry: {feature}");
    assert_eq!(feature["main"]["behind"], 1, "entry: {feature}");
    assert_eq!(feature["main"]["diff"]["added"], 1, "entry: {feature}");
}

/// `wt list statusline` is a separate entry point from `wt list` (it calls
/// `populate_item` directly, not `collect()`) and renders on every Claude Code
/// prompt inside the managed read-only sandbox this targets. Its merge/conflict
/// probes must redirect too, or the statusline silently drops `main_state` and
/// the integration symbols in a read-only object database.
#[cfg(unix)]
#[rstest]
fn test_list_statusline_survives_read_only_object_database(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");

    let feature =
        repo.add_worktree_with_commit("feature", "feature.txt", "feature\n", "Add feature");
    repo.commit("main diverges");

    // All object-writing setup is done; freeze the object database.
    let _read_only = ReadOnlyObjectDirectory::new(&repo);

    // Statusline reports the current worktree, so run it from the feature tree.
    let output = repo
        .wt_command()
        .current_dir(&feature)
        .args(["list", "statusline", "--format", "json"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "wt list statusline must succeed with a read-only object database.\nstderr:\n{stderr}"
    );
    for marker in [
        "insufficient permission",
        "unable to create",
        "Operation not permitted",
        "failed to write",
    ] {
        assert!(
            !stdout.contains(marker) && !stderr.contains(marker),
            "a read-only object database leaked a write error ({marker}).\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    // The integration classification comes from the object-writing probe; it
    // must be present, not silently dropped to null.
    let items: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    let feature = &items[0];
    assert_eq!(feature["branch"], "feature", "entry: {feature}");
    assert_eq!(feature["main_state"], "diverged", "entry: {feature}");
}

/// A `wt list` that times out stops the summary command it leaves running.
/// Runs without a PTY: as a session leader, `wt` would SIGHUP its children on
/// exit and pass without cancelling anything.
#[cfg(unix)]
#[test]
fn test_list_timeout_cancels_hung_background_command() {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;

    let repo = TestRepo::standard_main_only();
    std::fs::write(repo.root_path().join("file.txt"), "changed\n").unwrap();
    repo.write_test_config(
        r#"
[list]
columns = ["branch", "summary"]

[commit.generation]
command = 'echo $$ > "$WORKTRUNK_TEST_PID_FILE"; exec sleep 120'
"#,
    );

    let scratch = crate::common::test_tempdir();
    let pid_file = scratch.path().join("hung.pid");

    let output = repo
        .wt_command()
        .args(["list"])
        .env("WORKTRUNK_TEST_PID_FILE", &pid_file)
        .env("WORKTRUNK_TEST_DRAIN_INACTIVITY_MS", "5000")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("timed out"),
        "expected inactivity timeout warning on stderr:\n{stderr}"
    );

    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    crate::common::wait_for("hung summary child to exit after wt list timeout", || {
        matches!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH))
    });
}
