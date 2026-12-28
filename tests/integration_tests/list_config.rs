//! Tests for `wt list` command with user config

use crate::common::{TestRepo, repo, setup_snapshot_settings};
use insta_cmd::assert_cmd_snapshot;
use rstest::rstest;
use std::fs;

#[rstest]
fn test_list_config_full_enabled(repo: TestRepo) {
    fs::write(
        repo.test_config_path(),
        r#"[list]
full = true
"#,
    )
    .unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_config_branches_enabled(repo: TestRepo) {
    // Create a branch without a worktree
    repo.run_git(&["branch", "feature"]);

    fs::write(
        repo.test_config_path(),
        r#"[list]
branches = true
"#,
    )
    .unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_config_branches_flag_overrides_file(repo: TestRepo) {
    // Create a branch without a worktree
    repo.run_git(&["branch", "feature"]);

    fs::write(
        repo.test_config_path(),
        r#"[list]
branches = false
"#,
    )
    .unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        // CLI flag --branches should override config
        cmd.arg("list").arg("--branches");

        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_config_full_and_branches(repo: TestRepo) {
    // Create a branch without a worktree
    repo.run_git(&["branch", "feature"]);

    fs::write(
        repo.test_config_path(),
        r#"[list]
full = true
branches = true
"#,
    )
    .unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_no_config(repo: TestRepo) {
    // Create a branch without a worktree
    repo.run_git(&["branch", "feature"]);

    // No user config — verify defaults are used (branches not shown).

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_project_url_column(repo: TestRepo) {
    // Create project config with URL template
    repo.write_project_config(
        r#"[list]
url = "http://localhost:{{ branch | hash_port }}"
"#,
    );

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_json_url_fields(repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");
    // Create project config with URL template
    repo.write_project_config(
        r#"[list]
url = "http://localhost:{{ branch | hash_port }}"
"#,
    );

    let mut cmd = repo.wt_command();
    cmd.args(["list", "--format=json"]);

    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Parse JSON and verify URL fields
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let items = json.as_array().unwrap();
    assert!(!items.is_empty());

    let first = &items[0];
    // URL should be present with hash_port result (port in 10000-19999 range)
    let url = first["url"].as_str().unwrap();
    assert!(url.starts_with("http://localhost:"));
    let port: u16 = url.split(':').next_back().unwrap().parse().unwrap();
    assert!((10000..=19999).contains(&port));

    // url_active is present but we can't test its value - depends on whether
    // something happens to be listening on the hashed port
    assert!(first["url_active"].is_boolean());
}

#[rstest]
fn test_list_json_no_url_without_template(repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");
    // No project config means no URL template configured.

    let mut cmd = repo.wt_command();
    cmd.args(["list", "--format=json"]);

    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Parse JSON and verify URL fields are null
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let items = json.as_array().unwrap();
    assert!(!items.is_empty());

    let first = &items[0];
    // URL should be null when no template configured
    assert!(first["url"].is_null());
    assert!(first["url_active"].is_null());
}

///
/// Only worktrees should have URLs - branches without worktrees can't have running dev servers.
#[rstest]
fn test_list_url_with_branches_flag(mut repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");
    // Remove fixture worktrees and their branches to isolate test (keep only main worktree)
    repo.remove_fixture_worktrees();

    // Create a branch without a worktree
    repo.run_git(&["branch", "feature"]);

    // Create project config with URL template
    repo.write_project_config(
        r#"[list]
url = "http://localhost:{{ branch | hash_port }}"
"#,
    );

    let mut cmd = repo.wt_command();
    cmd.args(["list", "--branches", "--format=json"]);

    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Parse JSON
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let items = json.as_array().unwrap();
    assert_eq!(items.len(), 2); // main worktree + feature branch

    // Worktree should have URL, branch should not (no dev server running for branches)
    let worktree = items.iter().find(|i| i["kind"] == "worktree").unwrap();
    let branch = items.iter().find(|i| i["kind"] == "branch").unwrap();

    assert!(
        worktree["url"]
            .as_str()
            .unwrap()
            .starts_with("http://localhost:"),
        "Worktree should have URL"
    );
    assert!(
        branch["url"].is_null(),
        "Branch without worktree should not have URL"
    );
    assert!(
        branch["url_active"].is_null(),
        "Branch without worktree should not have url_active"
    );
}

#[rstest]
fn test_list_url_with_branch_variable(repo: TestRepo) {
    repo.write_test_config("[list]\njson-schema = 1\n");
    // Create project config with {{ branch }} in URL
    repo.write_project_config(
        r#"[list]
url = "http://localhost:8080/{{ branch }}"
"#,
    );

    let mut cmd = repo.wt_command();
    cmd.args(["list", "--format=json"]);

    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Parse JSON and verify URL contains branch name
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let items = json.as_array().unwrap();
    let first = &items[0];

    let url = first["url"].as_str().unwrap();
    assert_eq!(url, "http://localhost:8080/main");
}

/// Regression: setting a typed env-var override (e.g. `WORKTRUNK__LIST__TIMEOUT_MS`)
/// must not wipe unrelated fields in the same section.
///
/// Previously, the `config` crate's Environment source emitted values as strings,
/// so `timeout-ms: Option<u64>` failed to deserialize and the whole `UserConfig`
/// silently fell back to defaults — dropping `list.branches = true` and hiding
/// the `feature` branch from `wt list` output.
///
/// The snapshot captures both stdout (feature branch present with the
/// "1 branches" summary line) and the empty stderr (no silent fallback
/// warning) — if the fix regresses, the diff shows the missing branch.
#[rstest]
fn test_list_config_env_override_preserves_file_fields(repo: TestRepo) {
    // Create a branch without a worktree
    repo.run_git(&["branch", "feature"]);

    // Write to the test config path (the one `configure_wt_cmd` points
    // WORKTRUNK_CONFIG_PATH at); an XDG config under a temp HOME would be
    // ignored because WORKTRUNK_CONFIG_PATH takes precedence.
    fs::write(
        repo.test_config_path(),
        r#"[list]
branches = true
"#,
    )
    .unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        // Typed env-var override that must coerce a string → u64. The bug was
        // at deserialize time, so any value reproduces it; 0 (disabled) is
        // chosen so the timeout doesn't affect output.
        cmd.env("WORKTRUNK__LIST__TIMEOUT_MS", "0");
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

/// When `UserConfig::load()` fails (e.g. user config has a wrong field type),
/// `Repository::user_config()` falls back to defaults but must surface the
/// error on stderr — a silent `log::warn!` would hide it from anyone not
/// running with `RUST_LOG=warn`.
///
/// The snapshot pins both the warning prefix (`▲`) and the exact wording so
/// an accidental downgrade back to `log::warn!` or a rewording is caught.
#[rstest]
fn test_list_config_malformed_config_warns_on_stderr(repo: TestRepo) {
    // `list.branches` is typed `Option<bool>`; a string here fails serde
    // deserialization and triggers the fallback path.
    fs::write(
        repo.test_config_path(),
        r#"[list]
branches = "not-a-bool"
"#,
    )
    .unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

/// A project config that doesn't parse must warn on stderr and still list.
///
/// `wt switch` and `wt hook` fail hard on the same file, but `wt list` reads
/// project config only for decoration (`[list] url`, `[forge] platform`)
/// through accessors that shrug the error off — so before this warning a
/// broken `.config/wt.toml` left no trace on the command run most often, and
/// could sit there indefinitely.
///
/// The snapshot pins the whole contract: the `▲` warning naming the file in
/// the same shape the user-config layer uses, the parser's own output in a
/// gutter, exit 0, and the table on stdout below it.
#[rstest]
fn test_list_malformed_project_config_warns_and_still_lists(repo: TestRepo) {
    // Unclosed table header — the file cannot be parsed at all, so no part of
    // it survives into the listing.
    repo.write_project_config("[pre-merge\ntest = \"echo hi\"\n");

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

/// Every project-config load failure degrades the listing, not only a parse
/// error. A file that can't be read has no parser output to quote, so it warns
/// with the message that names it instead of a header-plus-gutter pair.
///
/// Asserted rather than snapshotted: the OS's wording for "that's a directory"
/// differs across the platforms the suite runs on.
#[rstest]
fn test_list_unreadable_project_config_warns_and_still_lists(repo: TestRepo) {
    // A directory where the file belongs: the path exists, the read fails.
    fs::create_dir_all(repo.root_path().join(".config").join("wt.toml")).unwrap();

    let mut cmd = repo.wt_command();
    cmd.arg("list");

    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "list must still succeed: {stderr}");
    assert!(
        stderr.contains('▲') && stderr.contains("Failed to read") && stderr.contains("skipping"),
        "expected a warning naming the unreadable file, got: {stderr}"
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("main"),
        "table should still render"
    );
}

/// When a WORKTRUNK_* env var override fails (e.g. a string value for a typed
/// field), the warning must blame env vars — not the config file — and list
/// the override vars currently set.
#[rstest]
fn test_list_config_env_override_bad_value_warns_on_stderr(repo: TestRepo) {
    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        // `list.branches` is Option<bool>; "not-a-bool" can't coerce.
        cmd.env("WORKTRUNK__LIST__BRANCHES", "not-a-bool");
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

/// A deprecated env var is canonicalized before its type is validated, so a
/// numeric-looking value for a String field stays a string after migration.
#[rstest]
fn test_list_config_env_deprecated_numeric_string_field(repo: TestRepo) {
    fs::write(repo.test_config_path(), "[list]\nbranches = true\n").unwrap();

    let mut cmd = repo.wt_command();
    cmd.env("WORKTRUNK__COMMIT_GENERATION__COMMAND", "42");
    cmd.args(["config", "show", "--format=json"]);

    let output = cmd.output().unwrap();
    assert!(output.status.success());
    let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        config["user"]["config"]["commit"]["generation"]["command"],
        "42"
    );
    assert!(output.stderr.is_empty());
}

/// Numeric-looking env var values for String fields must not break config
/// loading. WORKTRUNK_WORKTREE_PATH=42 should be treated as the string "42",
/// not the integer 42 (which would fail to deserialize into Option<String>).
#[rstest]
fn test_list_config_env_override_numeric_string_field(repo: TestRepo) {
    // `config show` reports the user config only when the file exists.
    fs::write(repo.test_config_path(), "[list]\nbranches = true\n").unwrap();

    let mut cmd = repo.wt_command();
    // worktree-path is Option<String>; "42" must round-trip as a string
    cmd.env("WORKTRUNK_WORKTREE_PATH", "42");
    cmd.args(["config", "show", "--format=json"]);

    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    // A rejected override still exits 0, warning "Ignoring env var overrides".
    assert!(
        stderr.is_empty(),
        "numeric string should not fail: {stderr}"
    );
    let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(config["user"]["config"]["worktree-path"], "42");
}

/// Mixed typed+string env vars: one var needs typed (e.g., timeout-ms is u64,
/// "100" → Integer) and another needs string (e.g., worktree-path is String,
/// "42" → String). Both must resolve correctly without dropping the config.
#[rstest]
fn test_list_config_env_override_mixed_typed_and_string(repo: TestRepo) {
    // Write a config file so we can verify it's preserved
    fs::write(repo.test_config_path(), "[list]\nbranches = true\n").unwrap();

    let mut cmd = repo.wt_command();
    // timeout-ms needs Integer(100) for u64 field
    cmd.env("WORKTRUNK__LIST__TIMEOUT_MS", "100");
    // worktree-path needs String("42") for Option<String> field
    cmd.env("WORKTRUNK_WORKTREE_PATH", "42");
    cmd.args(["config", "show", "--format=json"]);

    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "exit code should be 0: {stderr}");
    // A rejected override still exits 0, warning "Ignoring env var overrides".
    assert!(
        stderr.is_empty(),
        "mixed typed+string env vars should not fail: {stderr}"
    );
    let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let user = &config["user"]["config"];
    assert_eq!(user["list"]["timeout-ms"], 100);
    assert_eq!(user["worktree-path"], "42");
    // The file config survives alongside the env overrides.
    assert_eq!(user["list"]["branches"], true);
}

/// Bad env var with valid file config: the file config must be preserved.
/// Before the load_with_warnings refactor, any env var failure would drop
/// the entire config (including file-based settings) to defaults.
#[rstest]
fn test_list_config_env_override_bad_value_preserves_file_config(repo: TestRepo) {
    // File config enables branch listing
    fs::write(repo.test_config_path(), "[list]\nbranches = true\n").unwrap();
    repo.run_git(&["branch", "feature"]);

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        // Bad env var: "not-a-bool" for a bool field
        cmd.env("WORKTRUNK__LIST__BRANCHES", "not-a-bool");
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

/// Env var that deserializes successfully but fails validation (empty
/// worktree-path). Exercises the validation-after-env-overlay path.
#[rstest]
fn test_list_config_env_override_validation_failure(repo: TestRepo) {
    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        // Empty worktree-path deserializes as Some("") but fails validation
        cmd.env("WORKTRUNK_WORKTREE_PATH", "");
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_config_bad_env_override_keeps_valid_overrides(repo: TestRepo) {
    fs::write(
        repo.test_config_path(),
        "[list]\nbranches = true\ncolumns = [\"path\"]\n",
    )
    .unwrap();

    let mut cmd = repo.wt_command();
    cmd.env("WORKTRUNK__LIST__COLUMNS", "oops")
        .env("WORKTRUNK__LIST__FULL", "true")
        .env("WORKTRUNK_WORKTREE_PATH", "/tmp/zzz")
        .args(["config", "show", "--format=json"]);

    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config = serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap();
    let config = &config["user"]["config"];
    assert_eq!(config["list"]["branches"], true);
    assert_eq!(config["list"]["full"], true);
    assert_eq!(config["list"]["columns"], serde_json::json!(["path"]));
    assert_eq!(config["worktree-path"], "/tmp/zzz");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("WORKTRUNK__LIST__COLUMNS"), "{stderr}");
    assert!(!stderr.contains("WORKTRUNK__LIST__FULL"), "{stderr}");
    assert!(!stderr.contains("WORKTRUNK_WORKTREE_PATH"), "{stderr}");
}

#[rstest]
fn test_list_config_bad_env_override_keeps_repair_overrides(repo: TestRepo) {
    fs::write(repo.test_config_path(), "worktree-path = \"\"\n").unwrap();

    let mut cmd = repo.wt_command();
    cmd.env("WORKTRUNK__LIST__COLUMNS", "oops")
        .env("WORKTRUNK__LIST__FULL", "true")
        .env("WORKTRUNK_WORKTREE_PATH", "/tmp/zzz")
        .arg("list");

    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("WORKTRUNK__LIST__COLUMNS"), "{stderr}");
    assert!(!stderr.contains("WORKTRUNK__LIST__FULL"), "{stderr}");
    assert!(!stderr.contains("WORKTRUNK_WORKTREE_PATH"), "{stderr}");
}

/// Independently valid file layers remain available while env settings discard
/// invalid or retired overrides.
#[rstest]
fn test_env_validation_preserves_merged_file_layers(repo: TestRepo) {
    let system_config = repo.root_path().join("system-config.toml");
    fs::write(
        &system_config,
        "worktree-path = \"/from-system\"\n[list]\nbranches = true\ncolumns = [\"path\"]\n[merge]\nrebase = false\n",
    )
    .unwrap();
    fs::write(
        repo.test_config_path(),
        "worktree-path = \"/from-user\"\n[merge]\nsquash = false\n",
    )
    .unwrap();

    let mut cmd = repo.wt_command();
    cmd.env("WORKTRUNK_SYSTEM_CONFIG_PATH", &system_config)
        .env("WORKTRUNK__SELECT__OBSOLETE", "old")
        .env("WORKTRUNK__LIST__COLUMNS", "oops")
        .env("WORKTRUNK__LIST__FULL", "true")
        .env("WORKTRUNK_WORKTREE_PATH", "/tmp/zzz")
        .args(["config", "show", "--format=json"]);

    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let config = serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap();
    let config = &config["user"]["config"];
    assert_eq!(config["list"]["branches"], true);
    assert_eq!(config["list"]["columns"], serde_json::json!(["path"]));
    assert_eq!(config["list"]["full"], true);
    assert_eq!(config["merge"]["rebase"], false);
    assert_eq!(config["merge"]["squash"], false);
    assert_eq!(config["worktree-path"], "/tmp/zzz");
    assert!(config.get("select").is_none());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("WORKTRUNK__LIST__COLUMNS"), "{stderr}");
    assert!(!stderr.contains("WORKTRUNK__SELECT__OBSOLETE"), "{stderr}");
    assert!(!stderr.contains("WORKTRUNK__LIST__FULL"), "{stderr}");
    assert!(!stderr.contains("WORKTRUNK_WORKTREE_PATH"), "{stderr}");
}

/// A bad project override must not undo a valid global override's repair,
/// even when that project error was already present in the file layer.
#[rstest]
#[case::repair_only(false)]
#[case::repair_with_invalid_override(true)]
fn test_env_project_error_does_not_undo_global_repair(
    repo: TestRepo,
    #[case] invalid_project_override: bool,
) {
    repo.run_git(&["branch", "feature"]);
    fs::write(
        repo.test_config_path(),
        "[list]\nbranches = true\n[projects.\"github.com/owner/repo\"]\nworktree-path = \"\"\n",
    )
    .unwrap();
    let mut cmd = repo.wt_command();
    cmd.env("WORKTRUNK_WORKTREE_PATH", "/tmp/zzz");
    if invalid_project_override {
        cmd.env(
            "WORKTRUNK__PROJECTS__GITHUB.COM/OWNER/REPO__WORKTREE_PATH",
            "",
        );
    }
    cmd.args(["list", "--format=json"]);

    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let list = serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap();
    assert!(
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["branch"] == "feature"),
        "the file layer's branch-listing setting must survive: {list}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    if invalid_project_override {
        assert!(
            stderr.contains("Ignoring env var overrides: WORKTRUNK__PROJECTS__GITHUB.COM/OWNER/REPO__WORKTREE_PATH="),
            "{stderr}"
        );
        assert!(!stderr.contains("Config validation warning"), "{stderr}");
        assert!(!stderr.contains("WORKTRUNK_WORKTREE_PATH"), "{stderr}");
    } else {
        assert!(stderr.is_empty(), "{stderr}");
    }
}

#[rstest]
fn test_project_custom_column_env_fields_are_atomic(repo: TestRepo) {
    repo.run_git(&[
        "remote",
        "set-url",
        "origin",
        "https://github.com/owner/repo.git",
    ]);
    fs::write(repo.test_config_path(), "").unwrap();

    let mut cmd = repo.wt_command();
    cmd.env(
        "WORKTRUNK__PROJECTS__GITHUB.COM/OWNER/REPO__LIST__CUSTOM_COLUMNS__TICKET__WIDTH",
        "20",
    )
    .env(
        "WORKTRUNK__PROJECTS__GITHUB.COM/OWNER/REPO__LIST__CUSTOM_COLUMNS__TICKET__TEMPLATE",
        "{{ branch }}",
    )
    .args(["config", "show", "--format=json"]);

    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config = serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap();
    let column = &config["user"]["config"]["projects"]["github.com/owner/repo"]["list"]["custom-columns"]
        ["ticket"];
    assert_eq!(column["template"], "{{ branch }}");
    assert_eq!(column["width"], 20);
    assert!(output.stderr.is_empty());
}

/// A `--config-set` override is the highest-priority layer: it wins over the
/// config file. A file that disables branch listing is overridden back on,
/// surfacing the branch without a worktree.
#[rstest]
fn test_list_config_cli_override_beats_file(repo: TestRepo) {
    fs::write(repo.test_config_path(), "[list]\nbranches = false\n").unwrap();
    repo.run_git(&["branch", "feature"]);

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.args(["--config-set", "list.branches = true", "list"]);

        assert_cmd_snapshot!(cmd);
    });
}

/// A malformed `--config-set` fragment warns (attributed to `--config-set`,
/// listing the bad value) and leaves the file config intact — the branch is
/// still listed.
#[rstest]
fn test_list_config_cli_override_malformed_warns_on_stderr(repo: TestRepo) {
    fs::write(repo.test_config_path(), "[list]\nbranches = true\n").unwrap();
    repo.run_git(&["branch", "feature"]);

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.args(["--config-set", "garbage", "list"]);

        assert_cmd_snapshot!(cmd);
    });
}

/// `--config-set` is a `global` arg, so it applies in any position — including
/// after the subcommand. Pins that `wt list --config-set …` is accepted (and
/// takes effect: branch listing toggles on).
#[rstest]
fn test_list_config_cli_override_after_subcommand(repo: TestRepo) {
    fs::write(repo.test_config_path(), "[list]\nbranches = false\n").unwrap();
    repo.run_git(&["branch", "feature"]);

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.args(["list", "--config-set", "list.branches = true"]);

        assert_cmd_snapshot!(cmd);
    });
}

/// A *deprecated* key passed via `--config-set` is run through the same
/// deprecation migration as a config file (`merge.no-ff` → `merge.ff`), so the
/// override layer is accepted rather than dropped as unknown. The migration is
/// silent — an inline override has no file for `wt config update` to rewrite —
/// so no deprecation or `--config-set` warning appears and `list` runs
/// normally. (That the migrated value takes effect is covered by the
/// `apply_cli_overrides` unit tests and
/// `test_switch_config_set_migrates_deprecated_no_cd`; `list` output does not
/// reflect a `merge` key.)
#[rstest]
fn test_list_config_cli_override_deprecated_key_silently_migrated(repo: TestRepo) {
    fs::write(repo.test_config_path(), "[list]\nbranches = true\n").unwrap();
    repo.run_git(&["branch", "feature"]);

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.args(["--config-set", "merge.no-ff = true", "list"]);

        assert_cmd_snapshot!(cmd);
    });
}

/// Bad values in non-section fields (projects, skip-*-prompt) must still be
/// attributed to the file, not to env vars.
#[rstest]
fn test_list_config_malformed_non_section_field_warns_on_stderr(repo: TestRepo) {
    fs::write(
        repo.test_config_path(),
        "skip-shell-integration-prompt = \"not-a-bool\"\n",
    )
    .unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

/// Validation errors (e.g. empty worktree-path) are neither file parse
/// errors nor env-var errors — they fire after successful deserialization.
#[rstest]
fn test_list_config_validation_error_warns_on_stderr(repo: TestRepo) {
    fs::write(repo.test_config_path(), "worktree-path = \"\"\n").unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

/// System config with a section-field type error must be attributed to the file.
#[rstest]
fn test_list_config_malformed_system_config_warns_on_stderr(repo: TestRepo) {
    let system_config = repo.root_path().join("system-config.toml");
    fs::write(&system_config, "[list]\nbranches = \"not-a-bool\"\n").unwrap();

    let mut settings = setup_snapshot_settings(&repo);
    crate::common::add_path_placeholder_filter(
        &mut settings,
        r"_REPO_/system-config\.toml",
        "[TEST_SYSTEM_CONFIG_FILE]",
    );
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.env("WORKTRUNK_SYSTEM_CONFIG_PATH", &system_config);
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

/// System config with a non-section field type error must be attributed to the file.
#[rstest]
fn test_list_config_malformed_system_config_non_section_field(repo: TestRepo) {
    let system_config = repo.root_path().join("system-config.toml");
    fs::write(
        &system_config,
        "skip-shell-integration-prompt = \"not-a-bool\"\n",
    )
    .unwrap();

    let mut settings = setup_snapshot_settings(&repo);
    crate::common::add_path_placeholder_filter(
        &mut settings,
        r"_REPO_/system-config\.toml",
        "[TEST_SYSTEM_CONFIG_FILE]",
    );
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.env("WORKTRUNK_SYSTEM_CONFIG_PATH", &system_config);
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_custom_columns(repo: TestRepo) {
    // A vars-backed column (only feature-a has the key; other rows render
    // empty cells) and a filter-driven column with a value on every row.
    fs::write(
        repo.test_config_path(),
        r#"[list.custom-columns.Ticket]
template = "{{ vars.ticket }}"

[list.custom-columns.Codename]
template = "{{ branch | codename }}"
priority = 12
"#,
    )
    .unwrap();
    repo.run_git(&[
        "config",
        "worktrunk.state.feature-a.vars.ticket",
        "JIRA-1234",
    ]);

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_custom_column_empty_everywhere_dropped(repo: TestRepo) {
    // No branch has the vars key, so the column drops from the table
    // entirely (no header, no reserved width).
    fs::write(
        repo.test_config_path(),
        r#"[list.custom-columns.Ticket]
template = "{{ vars.ticket }}"
"#,
    )
    .unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_custom_columns_json(repo: TestRepo) {
    fs::write(
        repo.test_config_path(),
        r#"[list]
json-schema = 1

[list.custom-columns.Ticket]
template = "{{ vars.ticket }}"
"#,
    )
    .unwrap();
    repo.run_git(&[
        "config",
        "worktrunk.state.feature-a.vars.ticket",
        "JIRA-1234",
    ]);

    let mut cmd = repo.wt_command();
    cmd.args(["list", "--format=json"]);

    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let items = json.as_array().unwrap();

    let by_branch = |branch: &str| {
        items
            .iter()
            .find(|item| item["branch"] == branch)
            .unwrap_or_else(|| panic!("no item for branch {branch}"))
    };

    // Rendered value keyed by header; rows with an empty cell omit the key
    assert_eq!(by_branch("feature-a")["columns"]["Ticket"], "JIRA-1234");
    assert!(by_branch("feature-b")["columns"].is_null());
}

#[rstest]
fn test_list_custom_column_git_branch(repo: TestRepo) {
    // A git.branch column reads the branch's own git config under
    // branch.<name>.*, with no `wt config state vars set` round-trip. The
    // git-native multi-line description is reduced to its first line.
    fs::write(
        repo.test_config_path(),
        r#"[list]
json-schema = 1

[list.custom-columns.Jira]
template = "{{ git.branch.jira }}"

[list.custom-columns.Summary]
template = "{{ git.branch.description | lines | first }}"
"#,
    )
    .unwrap();
    repo.run_git(&["config", "branch.feature-a.jira", "HWINFCI-2810"]);
    repo.run_git(&[
        "config",
        "branch.feature-a.description",
        "Add telemetry\n\n# Description\nlong body",
    ]);

    let mut cmd = repo.wt_command();
    cmd.args(["list", "--format=json"]);

    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let items = json.as_array().unwrap();
    let by_branch = |branch: &str| {
        items
            .iter()
            .find(|item| item["branch"] == branch)
            .unwrap_or_else(|| panic!("no item for branch {branch}"))
    };

    let cols = &by_branch("feature-a")["columns"];
    assert_eq!(cols["Jira"], "HWINFCI-2810");
    assert_eq!(cols["Summary"], "Add telemetry");
    // A branch without any branch.<name>.* keys renders no custom cells.
    assert!(by_branch("feature-b")["columns"].is_null());
}

#[rstest]
fn test_list_custom_column_invalid_template(repo: TestRepo) {
    // An unknown top-level variable aborts wt list with the available set
    fs::write(
        repo.test_config_path(),
        r#"[list.custom-columns.Ticket]
template = "{{ branhc }}"
"#,
    )
    .unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.arg("list");

        assert_cmd_snapshot!(cmd);
    });
}

#[rstest]
fn test_list_custom_column_worktree_identity(repo: TestRepo) {
    // A template referencing worktree identity sets `needs_worktree`, so the
    // per-row worktree-data lookup runs: a worktree-attached row resolves the
    // directory name, a branch with no worktree falls back to an empty cell.
    fs::write(
        repo.test_config_path(),
        r#"[list]
json-schema = 1

[list.custom-columns.Dir]
template = "{{ worktree_name }}"
"#,
    )
    .unwrap();
    // A branch with no worktree — only visible with --branches.
    repo.run_git(&["branch", "lonely"]);

    let mut cmd = repo.wt_command();
    cmd.args(["list", "--branches", "--format=json"]);

    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let items = json.as_array().unwrap();

    let by_branch = |branch: &str| {
        items
            .iter()
            .find(|item| item["branch"] == branch)
            .unwrap_or_else(|| panic!("no item for branch {branch}"))
    };

    // Worktree-attached row: the Dir column is the worktree directory name.
    let feature_dir = by_branch("feature-a")["columns"]["Dir"]
        .as_str()
        .expect("feature-a has a Dir value");
    assert!(
        feature_dir.contains("feature-a"),
        "worktree row shows its directory name, got: {feature_dir}"
    );

    // Branch with no worktree: worktree_name is empty, so the cell is omitted.
    assert!(
        by_branch("lonely")["columns"].is_null(),
        "branch-only row has no worktree name, so the Dir cell is empty"
    );
}

/// `[list] columns` selects and reorders the built-in columns end-to-end:
/// only the listed columns appear (Commit, normally shown at this width, is
/// gone), in the configured order (Age before Branch), with the gutter always
/// present.
#[rstest]
fn test_list_config_columns_select_and_reorder(repo: TestRepo) {
    fs::write(
        repo.test_config_path(),
        r#"[list]
columns = ["age", "branch"]
"#,
    )
    .unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        // Wide enough that the default set (incl. Commit) would all fit, so an
        // absent Commit proves selection filtered it rather than width dropping.
        cmd.env("COLUMNS", "200");
        cmd.arg("list");

        let output = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "exit code should be 0: {stderr}");
        let stdout = String::from_utf8_lossy(&output.stdout);

        let header = stdout
            .lines()
            .find(|line| line.contains("Branch"))
            .unwrap_or_else(|| panic!("no header row in:\n{stdout}"));
        assert!(header.contains("Age"), "Age selected, got header: {header}");
        assert!(
            !header.contains("Commit"),
            "Commit not selected, should be absent: {header}"
        );
        assert!(
            !header.contains("Message"),
            "Message not selected, should be absent: {header}"
        );
        let age_at = header.find("Age").unwrap();
        let branch_at = header.find("Branch").unwrap();
        assert!(
            age_at < branch_at,
            "configured order puts Age before Branch: {header}"
        );
    });
}

/// Custom columns are addressable in `[list] columns` by their header. A named
/// custom renders interleaved with built-ins at its configured position, while a
/// custom omitted from a non-empty selection is hidden. Both use the `codename`
/// filter so every row has a value (an all-empty custom drops regardless).
#[rstest]
fn test_list_config_columns_select_custom(repo: TestRepo) {
    fs::write(
        repo.test_config_path(),
        r#"[list]
columns = ["branch", "Codename", "age"]

[list.custom-columns.Codename]
template = "{{ branch | codename }}"

[list.custom-columns.Owner]
template = "{{ branch | codename }}"
"#,
    )
    .unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.env("COLUMNS", "200");
        cmd.arg("list");

        let output = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "exit code should be 0: {stderr}");
        let stdout = String::from_utf8_lossy(&output.stdout);

        let header = stdout
            .lines()
            .find(|line| line.contains("Branch"))
            .unwrap_or_else(|| panic!("no header row in:\n{stdout}"));
        assert!(
            header.contains("Codename"),
            "a selected custom column renders: {header}"
        );
        assert!(
            !header.contains("Owner"),
            "a custom omitted from a non-empty selection is hidden: {header}"
        );
        let branch_at = header.find("Branch").unwrap();
        let codename_at = header.find("Codename").unwrap();
        let age_at = header.find("Age").unwrap();
        assert!(
            branch_at < codename_at && codename_at < age_at,
            "the custom sorts at its configured position between built-ins: {header}"
        );
    });
}

/// A narrowed `[list] columns` selection prunes the git work that fed only the
/// hidden columns — not just the rendered cells (#3133). With `["branch", "age"]`
/// no column consumes a background task, so `git status` (run by the
/// working-tree-diff task) never fires; the default set still runs it. Mirrors
/// the trace-based diagnosis on the issue, asserted on the `$ git …` debug log.
#[rstest]
fn test_list_config_columns_prune_unused_tasks(repo: TestRepo) {
    let run_list = |config: &str| -> String {
        if config.is_empty() {
            // Default column set: leave any prior config file out of the way.
            let _ = fs::remove_file(repo.test_config_path());
        } else {
            fs::write(repo.test_config_path(), config).unwrap();
        }
        let mut cmd = repo.wt_command();
        // The working-tree task's `git … status --porcelain` is logged only
        // under debug; capture it from stderr.
        cmd.env("RUST_LOG", "worktrunk=debug");
        cmd.arg("list");
        let output = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "exit code should be 0 for config {config:?}: {stderr}"
        );
        stderr.into_owned()
    };

    // Control: the default set shows the Status column, so the working-tree
    // task runs `git status --porcelain`.
    assert!(
        run_list("").contains("status --porcelain"),
        "default columns should run `git status` for the Status column"
    );

    // Branch + Age consume no task: nothing should run `git status`.
    let narrowed = run_list(
        r#"[list]
columns = ["branch", "age"]
"#,
    );
    assert!(
        !narrowed.contains("status --porcelain"),
        "a branch/age selection must not run `git status`:\n{narrowed}"
    );
}

/// A listed column overrides the `--full` preset gate — the positive counterpart
/// to the prune above. `--full` bundles `ci`/`summary` into the default table; it
/// doesn't gate a column named outright. So `columns = ["branch", "ci"]` renders
/// the CI column with no `--full`, where the default set hides it. Asserted on the
/// rendered header row (column enrolment, independent of whether `gh` is on PATH).
#[rstest]
fn test_list_config_listed_column_overrides_full_gate(repo: TestRepo) {
    let header_of = |config: &str| -> String {
        if config.is_empty() {
            let _ = fs::remove_file(repo.test_config_path());
        } else {
            fs::write(repo.test_config_path(), config).unwrap();
        }
        let mut cmd = repo.wt_command();
        cmd.arg("list");
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "exit code should be 0 for config {config:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        // The header row is the line naming the Branch column.
        stdout
            .lines()
            .find(|line| line.contains("Branch"))
            .unwrap_or_else(|| panic!("no header row for config {config:?}:\n{stdout}"))
            .to_string()
    };

    // Control: the default set without `--full` hides CI.
    assert!(
        !header_of("").contains("CI"),
        "the default non-full table should not show the CI column"
    );

    // Listing `ci` forces the column on without `--full`.
    let listed = header_of(
        r#"[list]
columns = ["branch", "ci"]
"#,
    );
    assert!(
        listed.contains("CI"),
        "listing `ci` should render the CI column without --full:\n{listed:?}"
    );
}

/// The task prune must not reach the JSON path. `wt list --format json` ignores
/// `[list] columns` (the `after_long_help` contract in `src/cli/mod.rs`), so
/// a narrowed selection that drops the Status
/// column from the table must not strip the status fields it feeds from JSON.
/// Regression for the review on #3274: the prune originally fired on every
/// non-picker render, silently nulling `working_tree`/`main`/`main_state` in
/// JSON for a configured column subset.
#[rstest]
fn test_list_json_ignores_columns_selection(repo: TestRepo) {
    // Dirty a worktree so its `working_tree` field carries an observable value;
    // that field is fed by the working-tree task the prune would skip.
    let feature_dir = repo.root_path().parent().unwrap().join("repo.feature-a");
    fs::write(feature_dir.join("dirty.txt"), "uncommitted\n").unwrap();

    let run_json = |config: &str| -> serde_json::Value {
        fs::write(repo.test_config_path(), config).unwrap();
        let mut cmd = repo.wt_command();
        cmd.args(["list", "--format=json"]);
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "exit code should be 0 for config {config:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };

    let working_tree_of = |json: &serde_json::Value| -> serde_json::Value {
        json.as_array()
            .unwrap()
            .iter()
            .find(|i| i["branch"] == "feature-a")
            .expect("feature-a row present")["working_tree"]
            .clone()
    };

    // Control: the default set emits the working_tree field, with the untracked
    // change visible.
    let default = run_json("[list]\njson-schema = 1\n");
    assert_eq!(
        working_tree_of(&default)["untracked"],
        serde_json::Value::Bool(true),
        "default columns should emit working_tree.untracked = true in JSON"
    );

    // A narrowed selection drops Status from the rendered table but must not
    // change JSON output: working_tree stays exactly as the default set emits.
    let narrowed = run_json(
        r#"[list]
json-schema = 1
columns = ["branch", "age"]
"#,
    );
    assert_eq!(
        working_tree_of(&narrowed),
        working_tree_of(&default),
        "`--format json` must ignore `[list] columns` and emit working_tree regardless of the selection"
    );
}

/// A listed `ci` renders the CI column in the table without `--full` (asserted
/// in `test_list_config_listed_column_overrides_full_gate`), but `--format
/// json` plans off `--full` alone (#3787). Asserted on schema 2's
/// `collected.ci`, which records what the plan requested rather than what a
/// fetch returned — so this needs no forge and no `gh` on PATH.
#[rstest]
fn test_list_json_columns_selection_does_not_force_ci(repo: TestRepo) {
    let collected = |config: &str, full: bool| -> serde_json::Value {
        fs::write(repo.test_config_path(), config).unwrap();
        let mut cmd = repo.wt_command();
        cmd.args(["list", "--format=json"]);
        if full {
            cmd.arg("--full");
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "exit code should be 0 for config {config:?} (full={full}): {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        json["collected"].clone()
    };

    // Control: no selection, no `--full` — nothing gated was requested.
    assert_eq!(
        collected(SCHEMA_2_ONLY, false)["ci"],
        serde_json::Value::Bool(false),
        "plain `--format json` should not request CI data"
    );

    // Listing `ci` shows the column in the table, but leaves JSON's plan alone.
    assert_eq!(
        collected(SCHEMA_2_WITH_CI_COLUMN, false)["ci"],
        serde_json::Value::Bool(false),
        "a listed `ci` column must not force the forge fetch on for `--format json`"
    );

    // `--full` is the switch that does turn it on, listed or not.
    assert_eq!(
        collected(SCHEMA_2_WITH_CI_COLUMN, true)["ci"],
        serde_json::Value::Bool(true),
        "`--full` should still request CI data for `--format json`"
    );
}

const SCHEMA_2_ONLY: &str = r#"[list]
json-schema = 2
"#;

const SCHEMA_2_WITH_CI_COLUMN: &str = r#"[list]
json-schema = 2
columns = ["branch", "ci"]
"#;

/// `WORKTRUNK__LIST__COLUMNS` takes the same TOML array as the config file.
#[rstest]
fn test_list_config_columns_env_override(repo: TestRepo) {
    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.env("COLUMNS", "200");
        cmd.env("WORKTRUNK__LIST__COLUMNS", r#"["branch", "age"]"#);
        cmd.arg("list");
        assert_cmd_snapshot!(cmd);
    });
}

/// An unknown column name aborts `wt list` with a message that lists the valid
/// names, so a typo is self-correcting rather than silently rendering a
/// different table.
#[rstest]
fn test_list_config_columns_unknown_name_errors(repo: TestRepo) {
    fs::write(
        repo.test_config_path(),
        r#"[list]
columns = ["branch", "bogus"]
"#,
    )
    .unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.arg("list");

        let output = cmd.output().unwrap();
        assert!(
            !output.status.success(),
            "an unknown column name should abort wt list"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Unknown column"), "stderr: {stderr}");
        assert!(
            stderr.contains("bogus"),
            "stderr names the bad column: {stderr}"
        );
        assert!(
            stderr.contains("branch"),
            "stderr lists valid names: {stderr}"
        );
    });
}

/// The headline use case: `wt --config-set 'list.columns=[…]' list` renders a
/// reduced view for a single invocation. The TOML array parses natively in the
/// override fragment (no string splitting needed), winning over any config file.
#[rstest]
fn test_list_config_columns_cli_override(repo: TestRepo) {
    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = repo.wt_command();
        cmd.env("COLUMNS", "200");
        cmd.args([
            "--config-set",
            r#"list.columns = ["branch", "age"]"#,
            "list",
        ]);

        let output = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "exit code should be 0: {stderr}");
        let stdout = String::from_utf8_lossy(&output.stdout);

        let header = stdout
            .lines()
            .find(|line| line.contains("Branch"))
            .unwrap_or_else(|| panic!("no header row in:\n{stdout}"));
        assert!(header.contains("Age"), "Age selected: {header}");
        assert!(
            !header.contains("Commit"),
            "Commit not selected, should be absent: {header}"
        );
    });
}

/// `[list] url` shares the unified `ACTIVE_VARS` + `REPO_VARS` + `vars.*` +
/// `git.branch.*` context with `[list.custom-columns]`, so the documented Caddy
/// template (`{{ repo }}`) expands in both `wt list` and `wt list statusline`,
/// and full URL widths are measured directly without truncation.
#[rstest]
fn test_list_url_supports_repo_vars_and_warns_on_invalid_template(repo: TestRepo) {
    // 1. Caddy recipe with `{{ repo }}` expands in `wt list` and `wt list statusline`.
    repo.write_project_config(
        r#"[list]
url = "http://{{ branch | sanitize }}.{{ repo }}.localhost:8080"
"#,
    );
    let output = repo
        .wt_command()
        .env("COLUMNS", "200")
        .args(["list"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stdout.contains("http://main.repo.localhost:8080"),
        "expected full Caddy URL in wt list:\n{stdout}"
    );

    let sl = repo
        .wt_command()
        .args(["list", "statusline", "--format=json"])
        .output()
        .unwrap();
    let sl_stdout = String::from_utf8_lossy(&sl.stdout);
    assert!(
        sl.status.success(),
        "{}",
        String::from_utf8_lossy(&sl.stderr)
    );
    assert!(
        sl_stdout.contains("http://main.repo.localhost:8080"),
        "expected Caddy URL in statusline JSON:\n{sl_stdout}"
    );

    // 2. JSON-valued `vars` expressions in `[list] url` validate and render.
    repo.run_git(&[
        "config",
        "worktrunk.state.main.vars.app",
        r#"{"port": 3000}"#,
    ]);
    repo.write_project_config(
        r#"[list]
url = "http://localhost:{{ vars.app.port + 1 }}"
"#,
    );
    let output = repo
        .wt_command()
        .env("COLUMNS", "200")
        .args(["list"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stdout.contains("http://localhost:3001"),
        "expected JSON-var URL in wt list:\n{stdout}"
    );
    assert!(
        !stderr.contains("URL column is empty"),
        "JSON-var list.url should not warn:\n{stderr}"
    );

    // 3. Broken `list.url` warns with undefined-variable diagnostics, drops the
    // empty URL column without aborting `wt list`, and never reports `hidden: URL`.
    repo.write_project_config(
        r#"[list]
url = "http://localhost:{{ branhc | hash_port }}"
"#,
    );
    let output = repo
        .wt_command()
        .env("COLUMNS", "200")
        .args(["list"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "list should still succeed: {stderr}"
    );
    assert!(
        !stdout.contains("URL"),
        "broken list.url should not allocate an empty URL column:\n{stdout}"
    );
    assert!(
        !stderr.contains("hidden:"),
        "dropped empty URL column must not be reported as hidden:\n{stderr}"
    );
    use ansi_str::AnsiStr;
    insta::assert_snapshot!(stderr.ansi_strip(), @"
    ▲ URL column is empty: Failed to expand list.url: undefined variable branhc
      http://localhost:{{ branhc | hash_port }}
    ↳ Did you mean branch?
    ↳ Available variables: branch, commit, default_branch, git.branch.<key>, owner, primary_worktree_path, remote, remote_repo, remote_url, repo, repo_path, short_commit, upstream, vars.<key>, worktree_name, worktree_path

    ○ Showing 4 worktrees, 1 with changes, 3 ahead  (? untracked files  ^ primary worktree  | in sync with remote  ↑ ahead of default)
    ");

    // 4. `wt config show` also surfaces the invalid `list.url` warning.
    let show = repo.wt_command().args(["config", "show"]).output().unwrap();
    let show_out = String::from_utf8_lossy(&show.stdout);
    assert!(
        show_out.contains("URL column is empty") && show_out.contains("branhc"),
        "expected wt config show to warn on invalid list.url:\n{show_out}"
    );
}

/// `wt switch --execute` with `{{ vars.X }}` passes pre-flight validation and
/// expands against per-branch vars at execution time.
#[rstest]
fn test_switch_execute_validates_vars_reference(repo: TestRepo) {
    repo.run_git(&["config", "worktrunk.state.main.vars.port", "4321"]);
    let output = repo
        .wt_command()
        .args([
            "switch",
            "main",
            "--yes",
            "--execute",
            "echo",
            "--",
            "port={{ vars.port }}",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("port=4321"), "stdout: {stdout}");
}
