//! Tests for template examples shown in documentation.
//!
//! These tests verify that template expressions documented in docs/src/content/docs/ behave
//! as described. This catches operator precedence issues like the one fixed in PR #373
//! where `{{ 'db-' ~ branch | hash_port }}` was incorrectly documented without parentheses.
//!
//! Run with: `cargo test --test integration doc_templates`

use std::collections::HashMap;

use rstest::rstest;
use worktrunk::config::expand_template;
use worktrunk::git::Repository;
use worktrunk::shell_exec::ShellEscapeMode;

use crate::common::{TestRepo, repo};

/// Helper to compute hash_port for a string.
///
/// Must match `string_to_port()` in `src/config/expansion.rs`.
fn hash_port(s: &str) -> u16 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    10000 + (h.finish() % 10000) as u16
}

// =============================================================================
// Basic Variables (docs/src/content/docs/hook.md: Template variables table)
// =============================================================================

#[rstest]
fn test_doc_basic_variables(repo: TestRepo) {
    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::new();
    vars.insert("repo", "myproject");
    vars.insert("branch", "feature/auth");
    vars.insert("worktree_path", "/home/user/myproject.feature-auth");
    vars.insert("default_branch", "main");

    // Each variable substitutes correctly
    assert_eq!(
        expand_template(
            "{{ repo }}",
            &vars,
            ShellEscapeMode::Literal,
            &repository,
            "test"
        )
        .unwrap(),
        "myproject"
    );
    assert_eq!(
        expand_template(
            "{{ branch }}",
            &vars,
            ShellEscapeMode::Literal,
            &repository,
            "test"
        )
        .unwrap(),
        "feature/auth"
    );
    assert_eq!(
        expand_template(
            "{{ worktree_path }}",
            &vars,
            ShellEscapeMode::Literal,
            &repository,
            "test"
        )
        .unwrap(),
        "/home/user/myproject.feature-auth"
    );
    assert_eq!(
        expand_template(
            "{{ default_branch }}",
            &vars,
            ShellEscapeMode::Literal,
            &repository,
            "test"
        )
        .unwrap(),
        "main"
    );
}

// =============================================================================
// Sanitize Filter (docs/src/content/docs/hook.md: Filters table)
// "Replace `/` and `\` with `-`"
// =============================================================================

#[rstest]
fn test_doc_sanitize_filter(repo: TestRepo) {
    let mut vars = HashMap::new();
    let repository = Repository::at(repo.root_path()).unwrap();

    // From docs: {{ branch | sanitize }} replaces / and \ with -
    vars.insert("branch", "feature/foo");
    assert_eq!(
        expand_template(
            "{{ branch | sanitize }}",
            &vars,
            ShellEscapeMode::Literal,
            &repository,
            "test"
        )
        .unwrap(),
        "feature-foo",
        "sanitize should replace / with -"
    );

    vars.insert("branch", r"user\task");
    assert_eq!(
        expand_template(
            "{{ branch | sanitize }}",
            &vars,
            ShellEscapeMode::Literal,
            &repository,
            "test"
        )
        .unwrap(),
        "user-task",
        r"sanitize should replace \ with -"
    );

    // Nested paths
    vars.insert("branch", "user/feature/task");
    assert_eq!(
        expand_template(
            "{{ branch | sanitize }}",
            &vars,
            ShellEscapeMode::Literal,
            &repository,
            "test"
        )
        .unwrap(),
        "user-feature-task",
        "sanitize should handle multiple slashes"
    );
}

// =============================================================================
// Sanitize DB Filter (docs/src/content/docs/hook.md: Filters table)
// "Transform to database-safe identifier ([a-z0-9_], max 48 chars)"
// =============================================================================

#[rstest]
fn test_doc_sanitize_db_filter(repo: TestRepo) {
    let mut vars = HashMap::new();
    let repository = Repository::at(repo.root_path()).unwrap();

    // From docs: {{ branch | sanitize_db }} transforms to database-safe identifier
    // Output includes a 3-character hash suffix for uniqueness
    vars.insert("branch", "feature/auth-oauth2");
    let result = expand_template(
        "{{ branch | sanitize_db }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    assert!(
        result.starts_with("feature_auth_oauth2_"),
        "sanitize_db should replace non-alphanumeric with _ and lowercase, got: {result}"
    );

    // Leading digits get underscore prefix
    vars.insert("branch", "123-bug-fix");
    let result = expand_template(
        "{{ branch | sanitize_db }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    assert!(
        result.starts_with("_123_bug_fix_"),
        "sanitize_db should prefix leading digits with _, got: {result}"
    );

    // Uppercase conversion
    vars.insert("branch", "UPPERCASE.Branch");
    let result = expand_template(
        "{{ branch | sanitize_db }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    assert!(
        result.starts_with("uppercase_branch_"),
        "sanitize_db should convert to lowercase, got: {result}"
    );

    // Consecutive underscores collapsed
    vars.insert("branch", "a--b//c");
    let result = expand_template(
        "{{ branch | sanitize_db }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    assert!(
        result.starts_with("a_b_c_"),
        "sanitize_db should collapse consecutive underscores, got: {result}"
    );

    // Different inputs that would otherwise collide get different suffixes
    vars.insert("branch", "a-b");
    let result1 = expand_template(
        "{{ branch | sanitize_db }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    vars.insert("branch", "a_b");
    let result2 = expand_template(
        "{{ branch | sanitize_db }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    assert_ne!(
        result1, result2,
        "a-b and a_b should produce different outputs"
    );
}

#[rstest]
fn test_doc_sanitize_db_truncation(repo: TestRepo) {
    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::new();

    // Truncates to 48 characters (well within PostgreSQL's 63-char identifier limit)
    let long_branch = "a".repeat(100);
    vars.insert("branch", long_branch.as_str());
    let result = expand_template(
        "{{ branch | sanitize_db }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    assert_eq!(
        result.len(),
        48,
        "sanitize_db should truncate to 48 characters"
    );
}

// =============================================================================
// Hash Port Filter (docs/src/content/docs/hook.md: Filters table)
// "Hash to port 10000-19999"
// =============================================================================

#[rstest]
fn test_doc_hash_port_filter(repo: TestRepo) {
    let mut vars = HashMap::new();
    vars.insert("branch", "feature-foo");
    let repository = Repository::at(repo.root_path()).unwrap();

    let result = expand_template(
        "{{ branch | hash_port }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    let port: u16 = result.parse().expect("hash_port should produce a number");

    assert!(
        (10000..20000).contains(&port),
        "hash_port should produce port in range 10000-19999, got {port}"
    );

    // Deterministic
    let result2 = expand_template(
        "{{ branch | hash_port }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    assert_eq!(result, result2, "hash_port should be deterministic");
}

#[rstest]
#[case(Some("feature-auth"), "feature-auth")]
#[case(None, "/tmp/checkout/worktrunk")]
fn test_doc_dev_server_port(repo: TestRepo, #[case] branch: Option<&str>, #[case] port_key: &str) {
    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::from([("worktree_path", "/tmp/checkout/worktrunk")]);
    if let Some(branch) = branch {
        vars.insert("branch", branch);
    }

    let port = expand_template(
        "{{ branch | default(worktree_path) | hash_port }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    assert_eq!(port, hash_port(port_key).to_string());
}

// =============================================================================
// Concatenation with hash_port (docs/src/content/docs/tips-patterns.md)
// CRITICAL: These test the operator precedence issue from PR #373
// =============================================================================

#[rstest]
fn test_doc_hash_port_concatenation_precedence(repo: TestRepo) {
    // From docs/src/content/docs/tips-patterns.md:
    // "The `'db-' ~ branch` concatenation hashes differently than plain `branch`"
    //
    // The docs show: {{ ('db-' ~ branch) | hash_port }}
    // This should hash the concatenated string "db-feature", not "db-" + hash("feature")

    let mut vars = HashMap::new();
    vars.insert("branch", "feature");
    let repository = Repository::at(repo.root_path()).unwrap();

    // With parentheses (correct, as documented)
    let with_parens = expand_template(
        "{{ ('db-' ~ branch) | hash_port }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    let port_with_parens: u16 = with_parens.parse().unwrap();

    // Verify it hashes the concatenated string
    let expected_port = hash_port("db-feature");
    assert_eq!(
        port_with_parens, expected_port,
        "('db-' ~ branch) | hash_port should hash 'db-feature', not just 'feature'"
    );

    // Without parentheses (what the bug was) - this hashes just "branch" and prepends "db-"
    let without_parens = expand_template(
        "{{ 'db-' ~ branch | hash_port }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();

    // The result should be different because of precedence
    // Without parens: 'db-' ~ (branch | hash_port) = 'db-' ~ hash("feature")
    let port_just_branch = hash_port("feature");
    assert_eq!(
        without_parens,
        format!("db-{}", port_just_branch),
        "Without parens, 'db-' ~ branch | hash_port means 'db-' ~ (hash_port(branch))"
    );

    // The two results should NOT be equal
    assert_ne!(
        with_parens, without_parens,
        "Parentheses change the result - this is the PR #373 issue"
    );
}

#[rstest]
fn test_doc_hash_port_repo_branch_concatenation(repo: TestRepo) {
    // From docs/src/content/docs/hook.md, "Worktrunk filters"
    // ("Hash any string, including concatenations"):
    // dev = "npm run dev -- --port {{ (repo ~ '-' ~ branch) | hash_port }}"

    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::new();
    vars.insert("repo", "myapp");
    vars.insert("branch", "feature");

    let result = expand_template(
        "{{ (repo ~ '-' ~ branch) | hash_port }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    let port: u16 = result.parse().unwrap();

    // Should hash the full concatenated string
    let expected = hash_port("myapp-feature");
    assert_eq!(
        port, expected,
        "Should hash the concatenated string 'myapp-feature'"
    );
}

// =============================================================================
// Full Command Examples from Docs
// These test complete template strings from the documentation
// =============================================================================

#[rstest]
fn test_doc_example_database_vars(repo: TestRepo) {
    // From docs/src/content/docs/tips-patterns.md, "Database per worktree" —
    // the container name the `set-vars` step stores:
    //   container=postgres-{{ (repo ~ '-' ~ branch) | sanitize_db }}
    // The parentheses make `sanitize_db` apply to the joined name, not to
    // `branch` alone.

    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::new();
    vars.insert("repo", "myproject");
    vars.insert("branch", "feature/auth");

    let result = expand_template(
        "postgres-{{ (repo ~ '-' ~ branch) | sanitize_db }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();

    assert_eq!(
        result,
        format!(
            "postgres-{}",
            worktrunk::config::sanitize_db("myproject-feature/auth")
        )
    );
    assert!(
        result.starts_with("postgres-myproject_feature_auth_"),
        "Container name should sanitize the joined repo and branch, got: {result}"
    );
}

/// The first TOML fence in `docs/src/content/docs/<page>` containing `needle`.
fn doc_toml(page: &str, needle: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("docs/src/content/docs")
        .join(page);
    std::fs::read_to_string(path)
        .unwrap()
        .replace("\r\n", "\n")
        .split("```toml\n")
        .skip(1)
        .filter_map(|rest| rest.split_once("\n```").map(|(block, _)| block))
        .find(|block| block.contains(needle))
        .unwrap_or_else(|| panic!("no TOML example containing {needle:?} in {page}"))
        .to_owned()
}

/// Runs the "Database per worktree" `set-vars` step exactly as the docs write
/// it (read from the page, not copied here), through a `wt` alias so templates
/// expand as in a hook. An expansion test can't catch a command `wt`
/// rejects — the recipe once passed three pairs to one `vars set`, which takes
/// a single `KEY=VALUE`.
#[cfg(unix)]
#[rstest]
fn test_doc_example_database_set_vars_step_runs(repo: TestRepo) {
    let config: toml::Table = doc_toml("tips-patterns.md", "set-vars =").parse().unwrap();
    let set_vars = config["post-start"][0]["set-vars"].as_str().unwrap();

    let mut aliases = toml::Table::new();
    aliases.insert("set-vars".into(), set_vars.into());
    let mut user_config = toml::Table::new();
    user_config.insert("aliases".into(), aliases.into());
    repo.write_test_config(&toml::to_string(&user_config).unwrap());

    let mut cmd = repo.wt_command();
    crate::common::prepend_path(&mut cmd, crate::common::wt_bin().parent().unwrap());
    let output = cmd.args(["step", "set-vars"]).output().unwrap();
    assert!(
        output.status.success(),
        "set-vars step from the docs failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let port = repo
        .wt_command()
        .args(["config", "state", "vars", "get", "port"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&port.stdout).trim(),
        hash_port("db-main").to_string()
    );
}

#[rstest]
fn test_doc_example_database_url(repo: TestRepo) {
    // From docs/src/content/docs/tips-patterns.md, "Database per worktree" —
    // the `db-url` var the `set-vars` step stores:
    //   db-url='postgres://postgres:dev@localhost:{{ ('db-' ~ branch) | hash_port }}/{{ branch | sanitize_db }}'

    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::new();
    vars.insert("branch", "feature");

    let template = "postgres://postgres:dev@localhost:{{ ('db-' ~ branch) | hash_port }}/{{ branch | sanitize_db }}";

    let result = expand_template(
        template,
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();

    // `sanitize_db` appends a short hash suffix, so match the stable prefix.
    let expected_port = hash_port("db-feature");
    assert!(
        result.starts_with(&format!(
            "postgres://postgres:dev@localhost:{expected_port}/feature_"
        )),
        "db-url should carry the 'db-feature' port and the sanitized database name, got: {result}"
    );
}

#[rstest]
fn test_doc_example_dev_server(repo: TestRepo) {
    // From docs/src/content/docs/hook.md, "Worktrunk filters":
    // dev = "npm run dev -- --host {{ branch }}.localhost --port {{ branch | hash_port }}"

    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::new();
    vars.insert("branch", "feature-auth");

    let template = "npm run dev -- --host {{ branch }}.localhost --port {{ branch | hash_port }}";

    let result = expand_template(
        template,
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();

    let expected_port = hash_port("feature-auth");
    assert_eq!(
        result,
        format!("npm run dev -- --host feature-auth.localhost --port {expected_port}")
    );
}

#[rstest]
fn test_doc_example_vars_tojson(repo: TestRepo) {
    // From docs/src/content/docs/hook.md, "Template variables":
    // seed = "curl -X POST localhost:3000/seed -d {{ vars.config | tojson }}"
    //
    // `tojson` writes `'`, `<`, `>` and `&` as `\u` escapes, which JSON
    // parsers decode back.
    repo.run_git(&[
        "config",
        "worktrunk.state.main.vars.config",
        r#"{"port": 3000, "name": "it's"}"#,
    ]);

    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::new();
    vars.insert("branch", "main");

    let result = expand_template(
        "curl -X POST localhost:3000/seed -d {{ vars.config | tojson }}",
        &vars,
        ShellEscapeMode::Posix,
        &repository,
        "test",
    )
    .unwrap();
    assert_eq!(
        result,
        r#"curl -X POST localhost:3000/seed -d '{"name": "it\u0027s", "port": 3000}'"#
    );
}

const FEATURES_ALIAS: &str = "cargo test --features {{ vars.features | default('default') }}";
const ENV_HOOK: &str = "{{ vars.env | default('dev') }}";

#[rstest]
#[case::features_unset(FEATURES_ALIAS, "features", None, "cargo test --features default")]
#[case::features_set(FEATURES_ALIAS, "features", Some("fast"), "cargo test --features fast")]
#[case::env_unset(ENV_HOOK, "env", None, "dev")]
#[case::env_set(ENV_HOOK, "env", Some("staging"), "staging")]
fn test_doc_example_vars_default(
    repo: TestRepo,
    #[case] template: &str,
    #[case] key: &str,
    #[case] value: Option<&str>,
    #[case] expected: &str,
) {
    // From docs/src/content/docs/tips-patterns.md:
    // "`wt` aliases": test = "cargo test --features {{ vars.features | default('default') }}"
    // "Per-branch variables": `wt config state vars set env=staging`, then
    //   {{ vars.env | default('dev') }}
    if let Some(value) = value {
        let output = repo
            .wt_command()
            .args(["config", "state", "vars", "set", &format!("{key}={value}")])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "vars set failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::new();
    vars.insert("branch", "main");

    let result = expand_template(
        template,
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    assert_eq!(result, expected);
}

#[rstest]
fn test_doc_example_cmux_workspace_title(repo: TestRepo) {
    // From docs/src/content/docs/tips-patterns.md, cmux recipe:
    // jq -r --arg t {{ (repo | sanitize) ~ '/' ~ (branch | sanitize) }}

    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::new();
    vars.insert("repo", r"my/repo");
    vars.insert("branch", "feature/auth");

    let result = expand_template(
        "{{ (repo | sanitize) ~ '/' ~ (branch | sanitize) }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    // Matches the `--name {{ repo | sanitize }}/{{ branch | sanitize }}` the
    // recipe's pre-start hook gives the workspace.
    assert_eq!(result, "my-repo/feature-auth");
}

#[rstest]
fn test_doc_example_worktree_path_sanitize(repo: TestRepo) {
    // From docs/src/content/docs/tips-patterns.md, "Bare repository layout":
    // worktree-path = "{{ repo_path }}/../{{ branch | sanitize }}"

    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::new();
    vars.insert("branch", "feature/user/auth");
    vars.insert("repo_path", "/home/user/myproject/.git");

    let template = "{{ repo_path }}/../{{ branch | sanitize }}";

    let result = expand_template(
        template,
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    assert_eq!(result, "/home/user/myproject/.git/../feature-user-auth");
}

// =============================================================================
// Edge Cases
// =============================================================================

#[rstest]
fn test_doc_hash_port_empty_string(repo: TestRepo) {
    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::new();
    vars.insert("branch", "");

    let result = expand_template(
        "{{ branch | hash_port }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    let port: u16 = result.parse().unwrap();

    assert!(
        (10000..20000).contains(&port),
        "hash_port of empty string should still produce valid port"
    );
}

#[rstest]
fn test_doc_sanitize_no_slashes(repo: TestRepo) {
    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::new();
    vars.insert("branch", "simple-branch");

    let result = expand_template(
        "{{ branch | sanitize }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    assert_eq!(
        result, "simple-branch",
        "sanitize should be no-op without slashes"
    );
}

#[rstest]
fn test_doc_combined_filters(repo: TestRepo) {
    // sanitize then hash_port (not currently documented, but should work)
    let repository = Repository::at(repo.root_path()).unwrap();
    let mut vars = HashMap::new();
    vars.insert("branch", "feature/auth");

    let result = expand_template(
        "{{ branch | sanitize | hash_port }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    let port: u16 = result.parse().unwrap();

    // Should hash the sanitized version
    let expected = hash_port("feature-auth");
    assert_eq!(port, expected);
}

// =============================================================================
// worktree_path_of_branch Function
// =============================================================================

#[rstest]
fn test_worktree_path_of_branch_function_registered(repo: TestRepo) {
    // Test that worktree_path_of_branch function is callable and returns empty for nonexistent branch
    let repository = Repository::at(repo.root_path()).unwrap();
    let vars: HashMap<&str, &str> = HashMap::new();
    let result = expand_template(
        "{{ worktree_path_of_branch('nonexistent') }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    );
    assert_eq!(result.unwrap(), "");
}

/// Test that worktree_path_of_branch returns shell-escaped paths when shell_escape=true.
///
/// This is a regression test for the bug where worktree_path_of_branch returned raw paths
/// even when shell_escape=true, which could break hook commands on paths with spaces
/// like "/Users/john/My Projects/feature".
#[rstest]
fn test_worktree_path_of_branch_shell_escape(repo: TestRepo) {
    // Create a worktree with a space in the path to test shell escaping
    let worktree_path = repo.root_path().parent().unwrap().join("My Worktree");

    // Create a new branch and worktree
    repo.run_git(&["branch", "test-branch"]);
    repo.run_git(&[
        "worktree",
        "add",
        worktree_path.to_str().unwrap(),
        "test-branch",
    ]);

    let repository = Repository::at(repo.root_path()).unwrap();
    let vars: HashMap<&str, &str> = HashMap::new();

    // With shell_escape=false, path is returned literally
    let result_literal = expand_template(
        "{{ worktree_path_of_branch('test-branch') }}",
        &vars,
        ShellEscapeMode::Literal,
        &repository,
        "test",
    )
    .unwrap();
    // Path should contain "My Worktree" unescaped (spaces as-is, posix-style)
    assert!(
        result_literal.contains("My Worktree"),
        "Expected literal path with space, got: {result_literal}"
    );

    // With shell_escape=true, path should be escaped for safe shell usage
    let result_escaped = expand_template(
        "{{ worktree_path_of_branch('test-branch') }}",
        &vars,
        ShellEscapeMode::Posix,
        &repository,
        "test",
    )
    .unwrap();
    // Path should be quoted or escaped (shell_escape crate uses single quotes)
    assert!(
        result_escaped.contains('\'') || result_escaped.contains('\\'),
        "Expected shell-escaped path, got: {result_escaped}"
    );
    // The escaped path should still reference the worktree
    assert!(
        result_escaped.contains("My Worktree") || result_escaped.contains(r"My\ Worktree"),
        "Escaped path should reference worktree: {result_escaped}"
    );

    // Clean up worktree
    repo.run_git(&[
        "worktree",
        "remove",
        "--force",
        worktree_path.to_str().unwrap(),
    ]);
}

/// The nested `vars.config` example from `hook.md` falls back cleanly when
/// `vars.config` is unset and reads `port` once set.
#[rstest]
fn test_doc_nested_vars_default(repo: TestRepo) {
    let repository = Repository::at(repo.root_path()).unwrap();
    let config: toml::Table = doc_toml("hook.md", "vars.config").parse().unwrap();
    let template = config["post-start"]["dev"].as_str().unwrap();
    let vars = HashMap::from([("branch", "main")]);
    assert_eq!(
        expand_template(template, &vars, ShellEscapeMode::Posix, &repository, "test").unwrap(),
        "ENV=development npm start -- --port 3000"
    );

    repo.run_git(&[
        "config",
        "worktrunk.state.main.vars.config",
        r#"{"port": 8080}"#,
    ]);
    let repository = Repository::at(repo.root_path()).unwrap();
    assert_eq!(
        expand_template(template, &vars, ShellEscapeMode::Posix, &repository, "test").unwrap(),
        "ENV=development npm start -- --port 8080"
    );
}

/// The `move-changes` alias from `extending.md` restores staged/untracked work
/// when `wt switch --create` fails and leaves any older stash untouched on both
/// move and failure.
#[cfg(unix)]
#[rstest]
fn test_doc_move_changes_rollback_and_older_stash(repo: TestRepo) {
    repo.write_test_config(&doc_toml("extending.md", "move-changes = "));
    let run_move = |args: &[&str]| {
        let mut cmd = repo.wt_command();
        crate::common::prepend_path(&mut cmd, crate::common::wt_bin().parent().unwrap());
        cmd.arg("move-changes").args(args).output().unwrap()
    };

    // Keep an older stash around to verify the alias never pops someone else's stash.
    let root = repo.root_path();
    std::fs::write(root.join("older.txt"), "older").unwrap();
    repo.run_git(&["stash", "push", "--include-untracked", "--quiet"]);

    // Existing branch: switch fails, changes are restored, older stash stays intact.
    repo.create_branch("taken");
    std::fs::write(root.join("staged.txt"), "staged").unwrap();
    repo.run_git(&["add", "staged.txt"]);
    std::fs::write(root.join("untracked.txt"), "untracked").unwrap();
    let before = repo.git_output(&["status", "--porcelain"]);

    let failed = run_move(&["--to=taken"]);
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert_eq!(failed.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("already exists"), "{stderr}");
    assert_eq!(repo.git_output(&["status", "--porcelain"]), before);
    assert_eq!(repo.git_output(&["stash", "list"]).lines().count(), 1);

    // Move succeeds and trailing command fails: moved files land in the new
    // worktree and the older stash is still untouched.
    let moved_fail = run_move(&["--to=fresh", "--", "false"]);
    let stderr = String::from_utf8_lossy(&moved_fail.stderr);
    assert!(!moved_fail.status.success(), "{stderr}");
    assert!(!root.join("untracked.txt").exists(), "{stderr}");
    let moved = root.parent().unwrap().join("repo.fresh/untracked.txt");
    assert_eq!(std::fs::read_to_string(moved).unwrap(), "untracked");
    assert_eq!(repo.git_output(&["stash", "list"]).lines().count(), 1);
}

/// The Caddy reverse-proxy recipe in `tips-patterns.md` renders valid shell-
/// escaped JSON for ordinary and special-character repo/branch names.
#[rstest]
fn test_doc_caddy_reverse_proxy_recipe(repo: TestRepo) {
    let repository = Repository::at(repo.root_path()).unwrap();
    let config: toml::Table = doc_toml("tips-patterns.md", "reverse_proxy")
        .parse()
        .unwrap();
    let proxy = config["post-start"]["proxy"].as_str().unwrap();
    let pre_remove = config["pre-remove"]["proxy"].as_str().unwrap();

    for (repo_name, branch) in [
        ("myproject", "feature/auth"),
        ("my'project", "fix/it's broken"),
    ] {
        let vars = HashMap::from([("repo", repo_name), ("branch", branch)]);
        let rendered =
            expand_template(proxy, &vars, ShellEscapeMode::Posix, &repository, "test").unwrap();
        let expected_port = hash_port(branch);
        assert!(
            rendered.contains(&format!("127.0.0.1:{expected_port}")),
            "expected port {expected_port} in:\n{rendered}"
        );
        assert!(rendered.contains("'@id'") || rendered.contains("\"@id\""));

        let remove_rendered = expand_template(
            pre_remove,
            &vars,
            ShellEscapeMode::Posix,
            &repository,
            "test",
        )
        .unwrap();
        assert!(
            remove_rendered.contains("http://localhost:2019/id/wt:"),
            "expected route DELETE URL in:\n{remove_rendered}"
        );
    }
}
