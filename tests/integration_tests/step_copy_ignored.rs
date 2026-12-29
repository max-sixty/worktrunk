//! Integration tests for `wt step copy-ignored`

use crate::common::{TestRepo, make_snapshot_cmd, make_snapshot_cmd_with_global_flags, repo};
use insta_cmd::assert_cmd_snapshot;
use rstest::rstest;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Pin the reflink half of the copy summary, which is otherwise a property of
/// the filesystem under the test's temp directory — APFS reflinks, the ext4 and
/// NTFS runners cannot, and no one snapshot holds on all three. The copy still
/// attempts a reflink either way; only the reported label is fixed.
///
/// **Every snapshot of a copy-ignored run in this file needs this**, via
/// [`snapshot_cmd`] / [`snapshot_cmd_with_global_flags`] or applied by hand
/// where a test builds its own command, as `test_copy_ignored_bare_repo` does.
/// Missing it is not silent — the snapshot passes wherever it was recorded and
/// fails on the other runners — but it costs a CI round-trip to find out.
///
/// The pin lives here rather than in `STATIC_TEST_ENV_VARS`, which would reach
/// every child and add a line to the `env:` block of all 996 snapshots that
/// record one, to make deterministic the ~12 that show this summary.
/// `copy_ignored_reports_a_full_copy` pins the opposite branch.
fn pin_reflink(mut cmd: Command, reflinked: bool) -> Command {
    cmd.env("WORKTRUNK_TEST_REFLINK", if reflinked { "1" } else { "0" });
    cmd
}

fn snapshot_cmd(repo: &TestRepo, subcommand: &str, args: &[&str], cwd: Option<&Path>) -> Command {
    pin_reflink(make_snapshot_cmd(repo, subcommand, args, cwd), true)
}

fn snapshot_cmd_with_global_flags(
    repo: &TestRepo,
    subcommand: &str,
    args: &[&str],
    cwd: Option<&Path>,
    global_flags: &[&str],
) -> Command {
    pin_reflink(
        make_snapshot_cmd_with_global_flags(repo, subcommand, args, cwd, global_flags),
        true,
    )
}
const CUSTOM_COPY_IGNORED_EXCLUDE_CONFIG: &str = r#"[step.copy-ignored]
exclude = [".custom-cache/"]
"#;

fn run_copy_ignored(repo: &TestRepo, feature_path: &Path) -> std::process::Output {
    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(feature_path)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "copy-ignored should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn run_copy_ignored_single_entry(repo: &TestRepo, feature_path: &Path) {
    let output = run_copy_ignored(repo, feature_path);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Copied 1 file"),
        "expected one copied file: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_worktree_project_config(worktree_path: &Path, contents: &str) {
    let config_dir = worktree_path.join(".config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("wt.toml"), contents).unwrap();
}

fn assert_copy_ignored_excluded(feature_path: &Path, excluded_dirs: &[&str], source: &str) {
    assert!(
        feature_path.join(".env").exists(),
        ".env should still be copied"
    );
    for excluded_dir in excluded_dirs {
        assert!(
            !feature_path.join(excluded_dir).exists(),
            "{} should be excluded by {}",
            excluded_dir,
            source
        );
    }
}

fn setup_copy_ignored_exclude_fixture(repo: &mut TestRepo) -> PathBuf {
    let feature_path = repo.add_worktree("feature");

    let ignored_entries = ".env\n.custom-cache/\n";

    fs::create_dir_all(repo.root_path().join(".custom-cache")).unwrap();
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(
        repo.root_path().join(".custom-cache").join("state.json"),
        "{}",
    )
    .unwrap();
    fs::write(repo.root_path().join(".gitignore"), ignored_entries).unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), ignored_entries).unwrap();

    feature_path
}

/// Test with no .worktreeinclude file and no gitignored files
#[rstest]
fn test_copy_ignored_no_worktreeinclude(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    // No .worktreeinclude file and no gitignored files → nothing to copy
    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored"],
        Some(&feature_path),
    ));
}

/// What an ext4 or NTFS user sees: no reflink, so every byte is written out and
/// the summary says so instead of repeating the line it would print on APFS.
///
/// Every other snapshot in this file pins the reflinked branch, so the two
/// together cover both wordings on all three CI platforms.
#[rstest]
fn test_copy_ignored_reports_a_full_copy(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();

    assert_cmd_snapshot!(pin_reflink(
        make_snapshot_cmd(&repo, "step", &["copy-ignored"], Some(&feature_path)),
        false,
    ));
}

/// Test default behavior: copies all gitignored files when no .worktreeinclude exists
#[rstest]
fn test_copy_ignored_default_copies_all(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create gitignored files but NO .worktreeinclude
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join("cache.db"), "cached data").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\ncache.db\n").unwrap();

    // Without .worktreeinclude, all gitignored files should be copied
    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored"],
        Some(&feature_path),
    ));

    // Verify both files were copied
    assert!(
        feature_path.join(".env").exists(),
        ".env should be copied without .worktreeinclude"
    );
    assert!(
        feature_path.join("cache.db").exists(),
        "cache.db should be copied without .worktreeinclude"
    );
}

#[rstest]
fn test_copy_ignored_excludes_project_config(mut repo: TestRepo) {
    let feature_path = setup_copy_ignored_exclude_fixture(&mut repo);
    repo.write_project_config(CUSTOM_COPY_IGNORED_EXCLUDE_CONFIG);
    write_worktree_project_config(&feature_path, CUSTOM_COPY_IGNORED_EXCLUDE_CONFIG);

    run_copy_ignored_single_entry(&repo, &feature_path);

    assert_copy_ignored_excluded(&feature_path, &[".custom-cache"], "project config");
}

#[rstest]
fn test_copy_ignored_excludes_user_config(mut repo: TestRepo) {
    let feature_path = setup_copy_ignored_exclude_fixture(&mut repo);
    repo.write_test_config(CUSTOM_COPY_IGNORED_EXCLUDE_CONFIG);

    run_copy_ignored_single_entry(&repo, &feature_path);

    assert_copy_ignored_excluded(&feature_path, &[".custom-cache"], "user config");
}

#[rstest]
fn test_copy_ignored_skips_built_in_excluded_dirs(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    let ignored_entries = ".conductor/\n.entire/\n.env\n";

    for dir in [".conductor", ".entire"] {
        fs::create_dir_all(repo.root_path().join(dir)).unwrap();
        fs::write(repo.root_path().join(dir).join("state.json"), dir).unwrap();
    }
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ignored_entries).unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), ignored_entries).unwrap();

    run_copy_ignored_single_entry(&repo, &feature_path);

    assert_copy_ignored_excluded(
        &feature_path,
        &[".conductor", ".entire"],
        "built-in excludes",
    );
}

/// Plant an ignored `config/local.yml` beside a tracked `config/app.yml`.
/// With a tracked sibling, `git ls-files --directory` lists the ignored file
/// itself rather than collapsing it to `config/`, so a `config/` pattern has
/// to reach it through its parent directory.
fn setup_ignored_file_in_tracked_dir(repo: &mut TestRepo) -> PathBuf {
    let config_dir = repo.root_path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("app.yml"), "tracked").unwrap();
    fs::write(repo.root_path().join(".gitignore"), "config/local.yml\n").unwrap();
    repo.run_git(&["add", "config/app.yml", ".gitignore"]);
    repo.run_git(&["commit", "-m", "Add tracked config"]);
    fs::write(config_dir.join("local.yml"), "secret").unwrap();
    repo.add_worktree("feature")
}

/// A `.worktreeinclude` directory pattern covers the ignored files inside
/// that directory, as it would in a `.gitignore`.
#[rstest]
fn test_copy_ignored_worktreeinclude_directory_pattern_covers_files(mut repo: TestRepo) {
    let feature_path = setup_ignored_file_in_tracked_dir(&mut repo);
    fs::write(repo.root_path().join(".worktreeinclude"), "config/\n").unwrap();

    run_copy_ignored_single_entry(&repo, &feature_path);

    assert_eq!(
        fs::read_to_string(feature_path.join("config/local.yml")).unwrap(),
        "secret"
    );
}

/// Inside a directory `git ls-files --directory` lists whole, only a line that
/// names a path selects: `/.cache/types/` finds its entry, while `.env`
/// selects neither `.cache/other/.env` nor `node_modules/pkg/.env`. A negation
/// can't re-include a path inside a selected directory. An include line naming
/// a directory only partly ignored (`build/`) selects just its ignored files.
#[rstest]
fn test_copy_ignored_worktreeinclude_reaches_inside_ignored_directory(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    let root = repo.root_path();
    for dir in [
        ".cache/types/sub",
        ".cache/other",
        "node_modules/pkg",
        "build",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for (file, contents) in [
        (".cache/types/sub/a.d.ts", "types"),
        (".cache/other/b", "other"),
        (".cache/other/.env", "cache secret"),
        ("node_modules/pkg/.env", "pkg secret"),
        ("node_modules/pkg/index.js", "pkg"),
        ("build/a.o", "object"),
        ("build/notes.txt", "notes"),
    ] {
        fs::write(root.join(file), contents).unwrap();
    }
    fs::write(
        root.join(".gitignore"),
        ".cache/\nnode_modules/\nbuild/*.o\n",
    )
    .unwrap();
    fs::write(
        root.join(".worktreeinclude"),
        "/.cache/types/\n!.cache/types/sub/\n.env\nbuild/\n",
    )
    .unwrap();

    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored", "--dry-run"],
        Some(&feature_path),
    ));

    run_copy_ignored(&repo, &feature_path);
    assert_eq!(
        fs::read_to_string(feature_path.join(".cache/types/sub/a.d.ts")).unwrap(),
        "types"
    );
    assert!(feature_path.join("build/a.o").exists());
    assert!(!feature_path.join(".cache/other").exists());
    assert!(!feature_path.join("node_modules").exists());
    assert!(!feature_path.join("build/notes.txt").exists());
}

/// Glob and `**/` lines that name a path select what they match inside
/// ignored directories, in a monorepo package and under `node_modules/` alike,
/// and leave `.env` matching only outside them: no package `.env` comes along
/// from beside a match.
#[rstest]
fn test_copy_ignored_worktreeinclude_glob_line_selects_only_its_match(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    let root = repo.root_path();
    for (file, contents) in [
        ("packages/foo/.cache/types/a.d.ts", "types"),
        ("packages/foo/node_modules/pkg/.env", "pkg"),
        ("node_modules/x/.cache/types/b.d.ts", "types"),
        ("node_modules/y/.env", "pkg"),
        (".env", "root"),
    ] {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    fs::write(root.join(".gitignore"), ".cache/\nnode_modules/\n.env\n").unwrap();
    fs::write(
        root.join(".worktreeinclude"),
        "packages/*/.cache/types/\n**/.cache/types/\n.env\n",
    )
    .unwrap();

    run_copy_ignored(&repo, &feature_path);
    for copied in [
        "packages/foo/.cache/types/a.d.ts",
        "node_modules/x/.cache/types/b.d.ts",
        ".env",
    ] {
        assert!(feature_path.join(copied).exists(), "{copied} not copied");
    }
    for left in ["packages/foo/node_modules", "node_modules/y"] {
        assert!(!feature_path.join(left).exists(), "{left} copied");
    }
}

/// An include pattern reaching inside an ignored directory stops at another
/// worktree checked out there: its files belong to that worktree.
#[rstest]
fn test_copy_ignored_worktreeinclude_skips_nested_worktree(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    let root = repo.root_path();
    fs::write(root.join(".gitignore"), ".cache/\n").unwrap();
    fs::write(
        root.join(".worktreeinclude"),
        ".cache/types/\n.cache/nested/notes.txt\n",
    )
    .unwrap();
    fs::create_dir_all(root.join(".cache/types")).unwrap();
    fs::write(root.join(".cache/types/a.d.ts"), "types").unwrap();
    repo.run_git(&["worktree", "add", "-b", "nested", ".cache/nested"]);
    fs::write(root.join(".cache/nested/notes.txt"), "nested").unwrap();

    run_copy_ignored(&repo, &feature_path);
    assert!(feature_path.join(".cache/types/a.d.ts").exists());
    assert!(!feature_path.join(".cache/nested").exists());
}

/// A `[step.copy-ignored].exclude` directory pattern skips the ignored files
/// inside that directory.
#[rstest]
fn test_copy_ignored_exclude_directory_pattern_covers_files(mut repo: TestRepo) {
    let feature_path = setup_ignored_file_in_tracked_dir(&mut repo);
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(
        repo.root_path().join(".gitignore"),
        "config/local.yml\n.env\n",
    )
    .unwrap();
    repo.write_test_config("[step.copy-ignored]\nexclude = [\"config/\"]\n");

    run_copy_ignored_single_entry(&repo, &feature_path);

    assert!(feature_path.join(".env").exists(), ".env should be copied");
    assert!(
        !feature_path.join("config/local.yml").exists(),
        "config/local.yml should be excluded by the config/ pattern"
    );
}

/// An invalid `[step.copy-ignored].exclude` pattern fails with the pattern named.
#[rstest]
fn test_copy_ignored_invalid_exclude_pattern(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    repo.write_test_config("[step.copy-ignored]\nexclude = [\"{unclosed\"]\n");

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Invalid [step.copy-ignored].exclude pattern \"{unclosed\""),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// An unreadable `.worktreeinclude` (here a directory) fails the command rather
/// than copying as if the file were absent.
#[rstest]
fn test_copy_ignored_unreadable_worktreeinclude(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::create_dir(repo.root_path().join(".worktreeinclude")).unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Failed to read"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Test with .worktreeinclude but nothing ignored
#[rstest]
fn test_copy_ignored_empty_intersection(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    // Create .worktreeinclude with a pattern
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();
    // But don't create .gitignore or .env file

    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored"],
        Some(&feature_path),
    ));
}

/// Test that files in .worktreeinclude but NOT in .gitignore are not copied
#[rstest]
fn test_copy_ignored_not_ignored_file(mut repo: TestRepo) {
    // Create feature worktree
    let feature_path = repo.add_worktree("feature");

    // Create .env file in main but it's not in .gitignore
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();

    // Create .worktreeinclude listing .env
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();

    // Run from feature worktree
    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored"],
        Some(&feature_path),
    ));
}

/// Test basic file copy: .env in both .gitignore and .worktreeinclude
#[rstest]
fn test_copy_ignored_basic(mut repo: TestRepo) {
    // Create feature worktree
    let feature_path = repo.add_worktree("feature");

    // Create .env file in main
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();

    // Add .env to .gitignore
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();

    // Create .worktreeinclude listing .env
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();

    // Run from feature worktree
    run_copy_ignored(&repo, &feature_path);

    // Verify file was copied
    let copied_env = feature_path.join(".env");
    assert!(
        copied_env.exists(),
        ".env should be copied to feature worktree"
    );
    assert_eq!(
        fs::read_to_string(&copied_env).unwrap(),
        "SECRET=value",
        ".env content should match"
    );
}

/// Git paths are byte strings on Linux. The `-z` discovery output must reach
/// the filesystem unchanged instead of replacing invalid UTF-8 with U+FFFD.
#[cfg(target_os = "linux")]
#[rstest]
fn test_copy_ignored_preserves_non_utf8_filename(mut repo: TestRepo) {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let feature_path = repo.add_worktree("feature");
    let name = OsString::from_vec(b"cache-\xff.bin".to_vec());
    fs::write(repo.root_path().join(&name), "payload").unwrap();
    fs::write(repo.root_path().join(".gitignore"), "cache-*.bin\n").unwrap();

    for (dry_run, outcome) in [(true, "planned"), (false, "copied")] {
        let mut command = repo.wt_command();
        command
            .args(["step", "copy-ignored", "--format=json"])
            .current_dir(&feature_path);
        if dry_run {
            command.arg("--dry-run");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "copy-ignored JSON failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(payload["outcome"], outcome);
        assert_eq!(payload["entries"][0]["path"], "cache-\u{fffd}.bin");
        assert_eq!(feature_path.join(&name).exists(), !dry_run);
    }

    assert_eq!(
        fs::read(feature_path.join(name)).unwrap(),
        b"payload",
        "copy-ignored must preserve the filename's original bytes"
    );
}

/// Test idempotent behavior: running twice should succeed (skips existing files)
#[rstest]
fn test_copy_ignored_idempotent(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Setup: .env file that matches both patterns
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();

    // Run copy-ignored twice - second run should succeed (skip existing)
    run_copy_ignored(&repo, &feature_path);
    run_copy_ignored(&repo, &feature_path);

    // File should still exist with original content
    assert_eq!(
        fs::read_to_string(feature_path.join(".env")).unwrap(),
        "SECRET=value"
    );
}

/// Test copying a single file in a subdirectory (creates parent dirs)
#[rstest]
fn test_copy_ignored_nested_file(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create a nested file that's gitignored
    let cache_dir = repo.root_path().join("cache");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(cache_dir.join("data.json"), r#"{"key": "value"}"#).unwrap();

    // Gitignore the specific file (not the directory)
    fs::write(repo.root_path().join(".gitignore"), "cache/data.json\n").unwrap();

    // Worktreeinclude the specific file
    fs::write(
        repo.root_path().join(".worktreeinclude"),
        "cache/data.json\n",
    )
    .unwrap();

    // Run from feature worktree
    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(output.status.success());

    // Verify file was copied (parent dir should be created)
    let copied_file = feature_path.join("cache").join("data.json");
    assert!(copied_file.exists(), "Nested file should be copied");
    assert_eq!(
        fs::read_to_string(&copied_file).unwrap(),
        r#"{"key": "value"}"#
    );
}

/// Test --dry-run shows what would be copied without copying
#[rstest]
fn test_copy_ignored_dry_run(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Setup: .env file that matches both patterns
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();

    // Run with --dry-run
    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored", "--dry-run"],
        Some(&feature_path),
    ));

    // Verify file was NOT copied
    let copied_env = feature_path.join(".env");
    assert!(
        !copied_env.exists(),
        ".env should NOT be copied in dry-run mode"
    );
}

/// Test copying a directory (e.g., target/)
#[rstest]
fn test_copy_ignored_directory(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create target directory with some files
    let target_dir = repo.root_path().join("target");
    fs::create_dir_all(target_dir.join("debug")).unwrap();
    fs::write(target_dir.join("debug").join("output"), "binary content").unwrap();
    fs::write(target_dir.join("CACHEDIR.TAG"), "cache tag").unwrap();

    // Add target to .gitignore
    fs::write(repo.root_path().join(".gitignore"), "target/\n").unwrap();

    // Create .worktreeinclude listing target
    fs::write(repo.root_path().join(".worktreeinclude"), "target/\n").unwrap();

    // Run from feature worktree
    run_copy_ignored(&repo, &feature_path);

    // Verify directory was copied with contents
    let copied_target = feature_path.join("target");
    assert!(copied_target.exists(), "target should be copied");
    assert!(
        copied_target.join("debug").join("output").exists(),
        "target/debug/output should be copied"
    );
    assert_eq!(
        fs::read_to_string(copied_target.join("debug").join("output")).unwrap(),
        "binary content"
    );
}

/// Copied files keep their source's mtime, as `cp -a` does. Cargo treats an
/// output newer than its sources as up to date, so a copied `target/` stamped
/// with the copy time would hide that the new worktree's sources changed.
#[rstest]
fn test_copy_ignored_preserves_source_mtimes(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    fs::create_dir_all(repo.root_path().join("target/debug")).unwrap();
    fs::write(repo.root_path().join(".gitignore"), "target/\n.env\n").unwrap();
    // One file reached through a directory entry, one as a top-level entry,
    // each with its own past mtime.
    let base = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
    let files = [
        ("target/debug/output", base),
        (
            "target/CACHEDIR.TAG",
            base + std::time::Duration::from_secs(7),
        ),
        (".env", base + std::time::Duration::from_secs(3)),
    ];
    for (name, mtime) in files {
        let path = repo.root_path().join(name);
        fs::write(&path, name).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }

    run_copy_ignored(&repo, &feature_path);

    for (name, mtime) in files {
        let copied = fs::metadata(feature_path.join(name)).unwrap();
        assert_eq!(copied.modified().unwrap(), mtime, "{name} mtime");
    }
}

/// Test glob patterns: .env.*
#[rstest]
fn test_copy_ignored_glob_pattern(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create multiple .env files
    fs::write(repo.root_path().join(".env"), "base").unwrap();
    fs::write(repo.root_path().join(".env.local"), "local").unwrap();
    fs::write(repo.root_path().join(".env.test"), "test").unwrap();

    // .gitignore with .env*
    fs::write(repo.root_path().join(".gitignore"), ".env*\n").unwrap();

    // .worktreeinclude with same pattern
    fs::write(repo.root_path().join(".worktreeinclude"), ".env*\n").unwrap();

    run_copy_ignored(&repo, &feature_path);

    // Verify all were copied
    assert!(feature_path.join(".env").exists());
    assert!(feature_path.join(".env.local").exists());
    assert!(feature_path.join(".env.test").exists());
}

/// Test same worktree source and destination
#[rstest]
fn test_copy_ignored_same_worktree(repo: TestRepo) {
    // Setup files
    fs::write(repo.root_path().join(".env"), "value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();

    // Run from main worktree (source = dest = main)
    assert_cmd_snapshot!(snapshot_cmd(&repo, "step", &["copy-ignored"], None,));
}

/// Test --from flag to specify source worktree
#[rstest]
fn test_copy_ignored_from_flag(mut repo: TestRepo) {
    // Create two worktrees
    let feature_a = repo.add_worktree("feature-a");
    let feature_b = repo.add_worktree("feature-b");

    // Create .env in feature-a (not in main)
    fs::write(feature_a.join(".env"), "from-feature-a").unwrap();

    // Add .env to .gitignore in feature-a (source worktree)
    fs::write(feature_a.join(".gitignore"), ".env\n").unwrap();

    // Create .worktreeinclude in feature-a
    fs::write(feature_a.join(".worktreeinclude"), ".env\n").unwrap();

    // Run from feature-b, copying from feature-a
    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored", "--from", "feature-a"],
        Some(&feature_b),
    ));

    // Verify file was copied
    assert!(feature_b.join(".env").exists());
    assert_eq!(
        fs::read_to_string(feature_b.join(".env")).unwrap(),
        "from-feature-a"
    );
}

/// Test that COW copies are independent (modifying one doesn't affect the other)
#[rstest]
fn test_copy_ignored_cow_independence(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create file in main
    fs::write(repo.root_path().join(".env"), "original").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();

    // Copy to feature
    run_copy_ignored(&repo, &feature_path);
    assert_eq!(
        fs::read_to_string(feature_path.join(".env")).unwrap(),
        "original"
    );

    // Modify the copy in feature
    fs::write(feature_path.join(".env"), "modified").unwrap();

    // Original should be unchanged
    assert_eq!(
        fs::read_to_string(repo.root_path().join(".env")).unwrap(),
        "original",
        "Original file should be unchanged after modifying copy"
    );
}

/// Test deep file patterns: **/.claude/settings.local.json
#[rstest]
fn test_copy_ignored_deep_pattern(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create nested .claude directory with settings
    let claude_dir = repo.root_path().join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(claude_dir.join("settings.local.json"), r#"{"key":"value"}"#).unwrap();

    // Add to .gitignore
    fs::write(
        repo.root_path().join(".gitignore"),
        "**/.claude/settings.local.json\n",
    )
    .unwrap();

    // Add to .worktreeinclude
    fs::write(
        repo.root_path().join(".worktreeinclude"),
        "**/.claude/settings.local.json\n",
    )
    .unwrap();

    run_copy_ignored(&repo, &feature_path);

    // Verify the nested file was copied
    assert!(
        feature_path
            .join(".claude")
            .join("settings.local.json")
            .exists()
    );
}

/// Test that nested .gitignore files are respected (not just root .gitignore)
#[rstest]
fn test_copy_ignored_nested_gitignore(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create a subdirectory with its own .gitignore
    let subdir = repo.root_path().join("config");
    fs::create_dir_all(&subdir).unwrap();

    // Create a file ignored by the nested .gitignore (not root)
    fs::write(subdir.join("local.json"), r#"{"local":true}"#).unwrap();

    // Add .gitignore ONLY in the subdirectory
    fs::write(subdir.join(".gitignore"), "local.json\n").unwrap();

    // Root .worktreeinclude should match the file
    fs::write(
        repo.root_path().join(".worktreeinclude"),
        "config/local.json\n",
    )
    .unwrap();

    run_copy_ignored(&repo, &feature_path);

    // Verify the file was copied (nested .gitignore was respected)
    assert!(
        feature_path.join("config").join("local.json").exists(),
        "File ignored by nested .gitignore should be copied"
    );
}

/// Test --to flag to specify destination worktree
#[rstest]
fn test_copy_ignored_to_flag(mut repo: TestRepo) {
    // Create two worktrees
    let feature_a = repo.add_worktree("feature-a");
    let feature_b = repo.add_worktree("feature-b");

    // Create .env in main
    fs::write(repo.root_path().join(".env"), "from-main").unwrap();

    // Add .env to .gitignore in main
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();

    // Create .worktreeinclude in main
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();

    // Run from feature-a, copying from main (default) to feature-b (explicit)
    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored", "--to", "feature-b"],
        Some(&feature_a),
    ));

    // Verify file was copied to feature-b (not feature-a)
    assert!(feature_b.join(".env").exists());
    assert!(!feature_a.join(".env").exists());
    assert_eq!(
        fs::read_to_string(feature_b.join(".env")).unwrap(),
        "from-main"
    );
}

/// Test --from with a branch that has no worktree
#[rstest]
fn test_copy_ignored_from_nonexistent_worktree(repo: TestRepo) {
    // Create a branch without a worktree
    repo.git_command()
        .args(["branch", "orphan-branch"])
        .run()
        .unwrap();

    // Try to copy from a branch with no worktree
    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored", "--from", "orphan-branch"],
        None,
    ));
}

/// Test --to with a branch that has no worktree
#[rstest]
fn test_copy_ignored_to_nonexistent_worktree(repo: TestRepo) {
    // Create a branch without a worktree
    repo.git_command()
        .args(["branch", "orphan-branch"])
        .run()
        .unwrap();

    // Setup a file to copy
    fs::write(repo.root_path().join(".env"), "value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();

    // Try to copy to a branch with no worktree
    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored", "--to", "orphan-branch"],
        None,
    ));
}

/// Test copy-ignored when default branch has no worktree
///
/// When the default branch (main) has no worktree, copy-ignored falls back to
/// the main worktree (the original clone directory) for non-bare repos.
#[rstest]
fn test_copy_ignored_no_default_branch_worktree(mut repo: TestRepo) {
    // Create a feature worktree and switch main worktree to a different branch
    let feature_path = repo.add_worktree("feature");
    repo.switch_primary_to("develop"); // main worktree is now on 'develop', not 'main'

    // Set up ignored file in the main worktree (which is now on 'develop')
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();

    // Copy from feature - should use main worktree as source (primary_worktree fallback)
    run_copy_ignored(&repo, &feature_path);

    // Verify file was copied from main worktree
    assert!(
        feature_path.join(".env").exists(),
        ".env should be copied from main worktree"
    );
}

/// Test copy-ignored in a bare repository setup
///
/// This test reproduces GitHub issue #598: `wt step copy-ignored` fails in bare repo
/// with git's "fatal: this operation must be run in a work tree"
#[test]
fn test_copy_ignored_bare_repo() {
    use crate::common::{BareRepoTest, TestRepoBase, setup_temp_snapshot_settings, wt_command};

    let test = BareRepoTest::new();

    // Create main worktree (default branch)
    let main_worktree = test.create_worktree("main", "main");
    test.commit_in(&main_worktree, "Initial commit on main");

    // Create a feature worktree
    let feature_worktree = test.create_worktree("feature", "feature");
    test.commit_in(&feature_worktree, "Feature work");

    // Create .env file in main (source worktree)
    fs::write(main_worktree.join(".env"), "SECRET=value").unwrap();

    // Add .env to .gitignore in main
    fs::write(main_worktree.join(".gitignore"), ".env\n").unwrap();

    // Create .worktreeinclude in main
    fs::write(main_worktree.join(".worktreeinclude"), ".env\n").unwrap();

    // Run copy-ignored from feature worktree (copies from main by default)
    let settings = setup_temp_snapshot_settings(test.temp_path());
    settings.bind(|| {
        let mut cmd = wt_command();
        test.configure_wt_cmd(&mut cmd);
        cmd.args(["step", "copy-ignored"])
            .current_dir(&feature_worktree);

        // Builds its own command rather than going through `snapshot_cmd`, so
        // the pin has to be applied by hand here.
        insta_cmd::assert_cmd_snapshot!(pin_reflink(cmd, true));
    });

    // Verify file was copied
    assert!(
        feature_worktree.join(".env").exists(),
        ".env should be copied to feature worktree"
    );
}

/// Test --force overwrites existing files in destination
#[rstest]
fn test_copy_ignored_force_overwrites(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create .env in main with original content
    fs::write(repo.root_path().join(".env"), "NEW_SECRET=updated").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();

    // Create existing .env in feature with different content (e.g., generated by env:setup)
    fs::write(feature_path.join(".env"), "OLD_SECRET=stale").unwrap();

    // An existing file is a successful skip: selected entries remain visible,
    // while counts report only actual copies.
    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--format=json"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["outcome"], "copied");
    assert_eq!(
        result["entries"],
        serde_json::json!([{"path": ".env", "kind": "file"}])
    );
    for count in ["files", "bytes", "reflinked", "written"] {
        assert_eq!(result[count], 0, "{result}");
    }
    assert_eq!(
        fs::read_to_string(feature_path.join(".env")).unwrap(),
        "OLD_SECRET=stale",
        "Without --force, existing file should not be overwritten"
    );

    // With --force: existing file SHOULD be overwritten
    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored", "--force"],
        Some(&feature_path),
    ));
    assert_eq!(
        fs::read_to_string(feature_path.join(".env")).unwrap(),
        "NEW_SECRET=updated",
        "With --force, existing file should be overwritten"
    );
}

/// Test --force works when destination file doesn't exist yet (no-op removal)
#[rstest]
fn test_copy_ignored_force_no_existing(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create .env in main only — feature has no .env
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();

    // --force on a fresh worktree should still copy successfully
    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored", "--force"],
        Some(&feature_path),
    ));
    assert_eq!(
        fs::read_to_string(feature_path.join(".env")).unwrap(),
        "SECRET=value",
        "With --force, file should be copied even when dest doesn't exist"
    );
}

/// `--force` leaves alone what the destination's branch tracks: a file ignored
/// in the source may hold uncommitted work there, at the top level or inside a
/// copied directory. Everything else is still replaced.
#[rstest]
fn test_copy_ignored_force_keeps_tracked_files(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    let write = |root: &std::path::Path, content: &str| {
        fs::create_dir_all(root.join("target/nested")).unwrap();
        for file in [
            ".env",
            "target/nested/tracked",
            "target/untracked",
            "target/deleted",
        ] {
            fs::write(root.join(file), content).unwrap();
        }
    };

    write(&feature_path, "committed");
    repo.git_command()
        .args(["add", ".env", "target/nested/tracked", "target/deleted"])
        .current_dir(&feature_path)
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Track files the source ignores"])
        .current_dir(&feature_path)
        .run()
        .unwrap();
    write(&feature_path, "uncommitted work");
    fs::remove_file(feature_path.join("target/deleted")).unwrap();

    write(repo.root_path(), "source");
    fs::write(repo.root_path().join(".gitignore"), ".env\ntarget/\n").unwrap();

    let read = |file: &str| fs::read_to_string(feature_path.join(file)).unwrap();

    // The preview names the files it would leave out.
    let output = repo
        .wt_command()
        .args([
            "step",
            "copy-ignored",
            "--force",
            "--dry-run",
            "--format=json",
        ])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    let preview: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        preview["entries"],
        serde_json::json!([{"path": "target", "kind": "dir"}])
    );
    insta::assert_snapshot!(String::from_utf8_lossy(&output.stderr), @"
    [33m▲[39m [33mNot overwriting 2 paths tracked in the destination:[39m
    [107m [0m .env
    [107m [0m target/nested/tracked
    ");

    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored", "--force"],
        Some(&feature_path),
    ), @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    [33m▲[39m [33mNot overwriting 2 paths tracked in the destination:[39m
    [107m [0m .env
    [107m [0m target/nested/tracked
    [32m✓[39m [32mCopied 2 files · 12 B[39m [90m(reflinked, no extra disk)[39m
    ");
    assert_eq!(read(".env"), "uncommitted work");
    assert_eq!(read("target/nested/tracked"), "uncommitted work");
    assert_eq!(read("target/untracked"), "source");
    assert_eq!(read("target/deleted"), "source");

    // With nothing else to copy, the warning is the whole answer.
    fs::remove_dir_all(repo.root_path().join("target")).unwrap();
    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored", "--force"],
        Some(&feature_path),
    ), @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    [33m▲[39m [33mNot overwriting 1 path tracked in the destination:[39m
    [107m [0m .env
    ");
    assert_eq!(read(".env"), "uncommitted work");
}

/// `--force` finds a tracked file through a symlinked directory too, and keeps a
/// tracked symlink.
#[rstest]
#[cfg(unix)]
fn test_copy_ignored_force_keeps_tracked_files_behind_symlinks(mut repo: TestRepo) {
    use ansi_str::AnsiStr;
    use std::os::unix::fs::symlink;

    let feature_path = repo.add_worktree("feature");
    fs::create_dir(feature_path.join("real")).unwrap();
    fs::write(feature_path.join("real/file"), "work").unwrap();
    symlink("elsewhere", feature_path.join("real/nested-link")).unwrap();
    symlink("elsewhere", feature_path.join("tracked-link")).unwrap();
    repo.git_command()
        .args(["add", "real/file", "real/nested-link", "tracked-link"])
        .current_dir(&feature_path)
        .run()
        .unwrap();
    symlink("real", feature_path.join("alias")).unwrap();

    fs::create_dir_all(repo.root_path().join("alias/nested-link")).unwrap();
    fs::write(repo.root_path().join("alias/file"), "source").unwrap();
    fs::write(repo.root_path().join("alias/nested-link/inside"), "source").unwrap();
    fs::write(repo.root_path().join("tracked-link"), "source").unwrap();
    fs::write(
        repo.root_path().join(".gitignore"),
        "alias/\ntracked-link\n",
    )
    .unwrap();

    for extra in [&["--dry-run"][..], &[]] {
        let output = repo
            .wt_command()
            .args(["step", "copy-ignored", "--force"])
            .args(extra)
            .current_dir(&feature_path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr)
            .ansi_strip()
            .into_owned();
        assert!(
            stderr.starts_with(
                "▲ Not overwriting 3 paths tracked in the destination:\n  alias/file\n  alias/nested-link\n  tracked-link\n"
            ),
            "{stderr}"
        );
    }
    assert_eq!(
        fs::read_to_string(feature_path.join("real/file")).unwrap(),
        "work"
    );
    assert_eq!(
        fs::read_link(feature_path.join("real/nested-link")).unwrap(),
        PathBuf::from("elsewhere")
    );
    assert_eq!(
        fs::read_link(feature_path.join("tracked-link")).unwrap(),
        PathBuf::from("elsewhere")
    );
}

/// Where git ignores case, a file can be on disk in another case than in the
/// index, and `--force` still finds it tracked.
#[rstest]
fn test_copy_ignored_force_keeps_tracked_file_in_another_case(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    repo.run_git(&["config", "core.ignoreCase", "true"]);
    fs::write(feature_path.join("Local.env"), "work").unwrap();
    repo.run_git_in(&feature_path, &["add", "Local.env"]);
    fs::rename(
        feature_path.join("Local.env"),
        feature_path.join("local.env"),
    )
    .unwrap();
    fs::write(repo.root_path().join("local.env"), "source").unwrap();
    fs::write(repo.root_path().join(".gitignore"), "local.env\n").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--force"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(feature_path.join("local.env")).unwrap(),
        "work"
    );
}

/// Test --force overwrites files and symlinks inside directories
#[rstest]
fn test_copy_ignored_force_directory(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create target directory with a file and a symlink in main
    let target_dir = repo.root_path().join("target");
    fs::create_dir_all(target_dir.join("debug")).unwrap();
    fs::write(target_dir.join("debug").join("output"), "new content").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("output", target_dir.join("debug").join("link")).unwrap();

    fs::write(repo.root_path().join(".gitignore"), "target/\n").unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), "target/\n").unwrap();

    // Create existing file and symlink in feature with different content/target
    fs::create_dir_all(feature_path.join("target").join("debug")).unwrap();
    fs::write(
        feature_path.join("target").join("debug").join("output"),
        "old content",
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        "old_target",
        feature_path.join("target").join("debug").join("link"),
    )
    .unwrap();

    // With --force: files and symlinks inside directory should be overwritten
    repo.wt_command()
        .args(["step", "copy-ignored", "--force"])
        .current_dir(&feature_path)
        .output()
        .unwrap();

    assert_eq!(
        fs::read_to_string(feature_path.join("target").join("debug").join("output")).unwrap(),
        "new content",
        "With --force, files inside directories should be overwritten"
    );
    #[cfg(unix)]
    assert_eq!(
        fs::read_link(feature_path.join("target").join("debug").join("link")).unwrap(),
        std::path::PathBuf::from("output"),
        "With --force, symlinks inside directories should be overwritten"
    );
}

#[cfg(unix)]
fn setup_copy_ignored_symlinked_dest_dir(repo: &mut TestRepo) -> (PathBuf, tempfile::TempDir) {
    let feature_path = repo.add_worktree("feature");

    let target_dir = repo.root_path().join("target");
    fs::create_dir_all(target_dir.join("debug")).unwrap();
    fs::write(target_dir.join("debug").join("output"), "copied content").unwrap();
    fs::write(repo.root_path().join(".gitignore"), "target/\n").unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), "target/\n").unwrap();

    let outside = worktrunk::testing::tempdir().unwrap();
    let outside_target = outside.path().join("target");
    fs::create_dir_all(&outside_target).unwrap();
    fs::write(outside_target.join("sentinel"), "keep me").unwrap();
    std::os::unix::fs::symlink(&outside_target, feature_path.join("target")).unwrap();

    (feature_path, outside)
}

#[cfg(unix)]
fn assert_copy_ignored_rejects_symlinked_dest_dir(repo: &TestRepo, feature_path: &Path) {
    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(feature_path)
        .output()
        .unwrap();

    assert!(!output.status.success(), "copy-ignored should fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("refusing to write outside destination worktree"),
        "expected outside-destination error, got: {stderr}",
    );
}

#[cfg(unix)]
fn assert_symlinked_dest_outside_unchanged(outside: &tempfile::TempDir) {
    let outside_target = outside.path().join("target");
    assert_eq!(
        fs::read_to_string(outside_target.join("sentinel")).unwrap(),
        "keep me",
        "sentinel outside destination worktree should remain unchanged",
    );
    assert!(
        !outside_target.join("debug").join("output").exists(),
        "copy-ignored should not write through destination directory symlink",
    );
}

/// Refuse to copy through destination directory symlinks.
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_rejects_symlinked_destination_directory(mut repo: TestRepo) {
    let (feature_path, outside) = setup_copy_ignored_symlinked_dest_dir(&mut repo);

    assert_copy_ignored_rejects_symlinked_dest_dir(&repo, &feature_path);
    assert_symlinked_dest_outside_unchanged(&outside);
}

/// A file an include pattern names inside an ignored directory is refused
/// before any directory gets created beyond the destination's symlink.
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_nested_file_creates_nothing_through_symlink(mut repo: TestRepo) {
    let (feature_path, outside) = setup_copy_ignored_symlinked_dest_dir(&mut repo);
    fs::write(
        repo.root_path().join(".worktreeinclude"),
        "target/debug/output\n",
    )
    .unwrap();

    assert_copy_ignored_rejects_symlinked_dest_dir(&repo, &feature_path);
    assert!(!outside.path().join("target").join("debug").exists());
}

/// --force must not overwrite files through destination directory symlinks.
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_force_rejects_symlinked_destination_directory(mut repo: TestRepo) {
    let (feature_path, outside) = setup_copy_ignored_symlinked_dest_dir(&mut repo);

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--force"])
        .current_dir(&feature_path)
        .output()
        .unwrap();

    assert!(!output.status.success(), "copy-ignored --force should fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("refusing to write outside destination worktree"),
        "expected outside-destination error, got: {stderr}",
    );
    assert_symlinked_dest_outside_unchanged(&outside);
}

/// Test --verbose shows entries being copied (GitHub issue #1084)
#[rstest]
fn test_copy_ignored_verbose(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create gitignored files
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();

    // Run with -v (global verbose flag)
    assert_cmd_snapshot!(snapshot_cmd_with_global_flags(
        &repo,
        "step",
        &["copy-ignored"],
        Some(&feature_path),
        &["-v"],
    ));

    // Verify file was still copied
    assert!(feature_path.join(".env").exists());
}

/// Test --verbose with directory entries (GitHub issue #1084)
#[rstest]
fn test_copy_ignored_verbose_directory(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create target directory with files
    let target_dir = repo.root_path().join("target");
    fs::create_dir_all(target_dir.join("debug")).unwrap();
    fs::write(target_dir.join("debug").join("output"), "binary").unwrap();
    fs::write(repo.root_path().join(".gitignore"), "target/\n").unwrap();

    assert_cmd_snapshot!(snapshot_cmd_with_global_flags(
        &repo,
        "step",
        &["copy-ignored"],
        Some(&feature_path),
        &["-v"],
    ));

    assert!(
        feature_path
            .join("target")
            .join("debug")
            .join("output")
            .exists()
    );
}

#[rstest]
fn test_copy_ignored_counts_files_not_entries(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create a directory with multiple files — the summary should count
    // individual files, not top-level entries.
    let target_dir = repo.root_path().join("target");
    fs::create_dir_all(target_dir.join("debug/deps")).unwrap();
    fs::write(target_dir.join("debug/output"), "bin1").unwrap();
    fs::write(target_dir.join("debug/deps/libfoo.rlib"), "lib").unwrap();
    fs::write(target_dir.join("debug/deps/libbar.rlib"), "lib").unwrap();
    fs::write(repo.root_path().join(".gitignore"), "target/\n").unwrap();

    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored"],
        Some(&feature_path),
    ));
}

/// Test idempotent behavior with broken symlinks after interrupted copy (GitHub issue #1084)
///
/// When ctrl+c interrupts a copy, broken symlinks may remain at the destination.
/// exists() follows symlinks and returns false for broken ones, so a naive check
/// would try to create a new symlink and fail with EEXIST.
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_broken_symlink_idempotent(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create directory with a symlink in main
    let target_dir = repo.root_path().join("target");
    fs::create_dir_all(&target_dir).unwrap();
    std::os::unix::fs::symlink("nonexistent", target_dir.join("link")).unwrap();

    fs::write(repo.root_path().join(".gitignore"), "target/\n").unwrap();

    // Simulate interrupted copy: create destination with a broken symlink
    let dest_target = feature_path.join("target");
    fs::create_dir_all(&dest_target).unwrap();
    std::os::unix::fs::symlink("old_target", dest_target.join("link")).unwrap();

    // Verify the broken symlink exists (symlink_metadata succeeds, but exists() returns false)
    assert!(dest_target.join("link").symlink_metadata().is_ok());

    // Run copy-ignored — should succeed (skip existing symlink), not fail with EEXIST
    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "copy-ignored should succeed with broken symlink at destination: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Without --force, the existing destination symlink is left alone.
    assert_eq!(
        fs::read_link(dest_target.join("link")).unwrap(),
        Path::new("old_target")
    );
}

/// Test that non-regular files (sockets) inside directories are skipped (GitHub issue #1084)
///
/// node_modules and similar directories can contain sockets or FIFOs.
/// These should be silently skipped instead of failing with
/// "source path is not an existing regular file".
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_skips_non_regular_files(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create target directory with a socket and a regular file
    let target_dir = repo.root_path().join("target");
    fs::create_dir_all(&target_dir).unwrap();
    let socket_path = target_dir.join("test.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
    fs::write(target_dir.join("data.txt"), "content").unwrap();

    fs::write(repo.root_path().join(".gitignore"), "target/\n").unwrap();

    // Should succeed, skipping the socket
    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "copy-ignored should succeed with socket in directory: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Regular file should be copied, socket should NOT be copied
    assert!(feature_path.join("target").join("data.txt").exists());
    assert!(!feature_path.join("target").join("test.sock").exists());
}

/// Test that top-level symlinks are copied as symlinks, not as regular files (GitHub issue #1488)
///
/// When `git ls-files` lists a symlink as a top-level entry (not inside a directory),
/// it should be recreated as a symlink in the destination, not copied as a regular file.
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_preserves_top_level_symlinks(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create a regular file and a symlink to it, both gitignored
    fs::write(repo.root_path().join("test_file"), "content").unwrap();
    std::os::unix::fs::symlink("test_file", repo.root_path().join("symlink_to_test_file")).unwrap();

    fs::write(
        repo.root_path().join(".gitignore"),
        "test_file\nsymlink_to_test_file\n",
    )
    .unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();

    assert!(output.status.success());

    // The symlink should be preserved as a symlink, not copied as a regular file
    let dest_symlink = feature_path.join("symlink_to_test_file");
    assert!(
        dest_symlink
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink(),
        "symlink_to_test_file should be a symlink, not a regular file"
    );
    assert_eq!(
        fs::read_link(&dest_symlink).unwrap(),
        std::path::PathBuf::from("test_file"),
        "symlink target should be preserved"
    );

    // The regular file should also be copied
    assert!(feature_path.join("test_file").exists());

    // Run again to exercise the idempotent skip path (symlink already exists)
    let output2 = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();

    assert!(output2.status.success());

    // Symlink should still be intact
    assert!(
        dest_symlink
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink(),
        "symlink should survive idempotent re-run"
    );
}

/// Test that symlinks inside directories are copied correctly
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_directory_with_symlinks(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create a gitignored directory containing a symlink
    let target_dir = repo.root_path().join("target");
    fs::create_dir_all(&target_dir).unwrap();
    fs::write(target_dir.join("data.txt"), "content").unwrap();
    std::os::unix::fs::symlink("data.txt", target_dir.join("link.txt")).unwrap();

    fs::write(repo.root_path().join(".gitignore"), "target/\n").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();

    assert!(output.status.success());

    // Both the regular file and the symlink should be copied
    assert!(feature_path.join("target").join("data.txt").exists());
    let link = feature_path.join("target").join("link.txt");
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(fs::read_link(&link).unwrap().to_str().unwrap(), "data.txt");
}

/// Test that copy errors include file paths in the message (GitHub issue #1084)
///
/// Tests both the directory recursive copy error path (copy_dir_recursive)
/// and the top-level file copy error path (step_copy_ignored main loop).
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_error_includes_path_directory(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let feature_path = repo.add_worktree("feature");

    // Create target directory with files
    let target_dir = repo.root_path().join("target");
    fs::create_dir_all(target_dir.join("sub")).unwrap();
    fs::write(target_dir.join("sub").join("file.txt"), "content").unwrap();

    fs::write(repo.root_path().join("aaa-cache"), "completed").unwrap();
    fs::write(repo.root_path().join(".gitignore"), "aaa-cache\ntarget/\n").unwrap();

    // Create destination target/sub as read-only so file copy fails
    let dest_sub = feature_path.join("target").join("sub");
    fs::create_dir_all(&dest_sub).unwrap();
    fs::set_permissions(&dest_sub, fs::Permissions::from_mode(0o555)).unwrap();

    // Copy should fail — error message should mention the file path
    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--format=json"])
        .current_dir(&feature_path)
        .output()
        .unwrap();

    // Restore permissions for cleanup
    fs::set_permissions(&dest_sub, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(!output.status.success());
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["files"], 1);
    assert_eq!(response["bytes"], 9);
    assert_eq!(
        fs::read_to_string(feature_path.join("aaa-cache")).unwrap(),
        "completed"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("copying"),
        "Error should mention the file path, got: {stderr}"
    );
}

/// Test that top-level file copy errors include file paths (GitHub issue #1084)
///
/// This exercises the error path in the main copy loop (not copy_dir_recursive).
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_error_includes_path_file(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let feature_path = repo.add_worktree("feature");

    // Create a top-level file that's gitignored
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();

    // Make the destination worktree root read-only so reflink_or_copy fails
    // with PermissionDenied (not AlreadyExists)
    fs::set_permissions(&feature_path, fs::Permissions::from_mode(0o555)).unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();

    // Restore permissions for cleanup
    fs::set_permissions(&feature_path, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("copying") && stderr.contains(".env"),
        "Error should mention the file path, got: {stderr}"
    );
}

/// Test that nested file copy errors mention the parent directory creation failure
///
/// Exercises the `create_dir_all(parent)` error path in the top-level file copy loop.
/// The existing `test_copy_ignored_error_includes_path_file` test uses a top-level file,
/// so it doesn't reach `create_dir_all`.
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_error_nested_file_parent_creation(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let feature_path = repo.add_worktree("feature");

    // Create a nested file that's individually gitignored (not as a directory)
    let cache_dir = repo.root_path().join("cache");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(cache_dir.join("data.json"), "content").unwrap();

    // Gitignore the specific file (not the directory) so git ls-files returns it as a file
    fs::write(repo.root_path().join(".gitignore"), "cache/data.json\n").unwrap();
    fs::write(
        repo.root_path().join(".worktreeinclude"),
        "cache/data.json\n",
    )
    .unwrap();

    // Make feature worktree root read-only so create_dir_all("cache/") fails
    fs::set_permissions(&feature_path, fs::Permissions::from_mode(0o555)).unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();

    // Restore permissions for cleanup
    fs::set_permissions(&feature_path, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("creating directory for") && stderr.contains("cache"),
        "Error should mention parent directory creation, got: {stderr}"
    );
}

/// Test that broken symlinks at the destination don't prevent copying regular files (GitHub #1547)
///
/// When copy-ignored runs and the destination already has a broken symlink where a
/// regular file would be copied, reflink_or_copy follows the symlink and gets ENOENT
/// instead of EEXIST. This should be treated as "already exists" (skip), not an error.
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_broken_symlink_at_dest_for_regular_file(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create a regular file in main that's gitignored
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();

    // Create a broken symlink at the destination where the file would be copied.
    // The target path has a non-existent parent dir so fs::copy fails with ENOENT.
    std::os::unix::fs::symlink("/nonexistent/path/file", feature_path.join(".env")).unwrap();

    // Verify it's a broken symlink (symlink_metadata succeeds, but exists() returns false)
    assert!(feature_path.join(".env").symlink_metadata().is_ok());
    assert!(!feature_path.join(".env").exists());

    // copy-ignored should succeed, skipping the broken symlink
    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "copy-ignored should succeed when destination has broken symlink: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Without --force, the existing destination symlink is left alone.
    assert_eq!(
        fs::read_link(feature_path.join(".env")).unwrap(),
        Path::new("/nonexistent/path/file")
    );
}

/// Test that broken symlinks inside directories don't prevent copying (GitHub #1547)
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_broken_symlink_in_dir_at_dest(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create target directory with a regular file in main
    let target_dir = repo.root_path().join("target");
    fs::create_dir_all(&target_dir).unwrap();
    fs::write(target_dir.join("data.txt"), "content").unwrap();
    fs::write(repo.root_path().join(".gitignore"), "target/\n").unwrap();

    // Create destination target dir with a broken symlink where data.txt would go
    let dest_target = feature_path.join("target");
    fs::create_dir_all(&dest_target).unwrap();
    std::os::unix::fs::symlink("/nonexistent/path/file", dest_target.join("data.txt")).unwrap();

    // copy-ignored should succeed, skipping the broken symlink
    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "copy-ignored should succeed when dir entry has broken symlink at dest: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Without --force, the existing destination symlink is left alone.
    assert_eq!(
        fs::read_link(dest_target.join("data.txt")).unwrap(),
        Path::new("/nonexistent/path/file")
    );
}

/// Test that directory permissions are preserved during copy (GitHub issue #1589)
///
/// When copying gitignored directories, the destination directories should have the
/// same permissions as the source directories. For example, a directory with mode 0700
/// should not become 0755 in the destination.
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_preserves_directory_permissions(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let feature_path = repo.add_worktree("feature");

    // Create a directory with restrictive permissions (0700)
    let test_dir = repo.root_path().join("test");
    fs::create_dir_all(&test_dir).unwrap();
    fs::write(test_dir.join("file"), "content").unwrap();
    fs::set_permissions(&test_dir, fs::Permissions::from_mode(0o700)).unwrap();

    // Add to .gitignore
    fs::write(repo.root_path().join(".gitignore"), "test\n").unwrap();

    // Run copy-ignored
    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "copy-ignored should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify directory was copied
    let dest_dir = feature_path.join("test");
    assert!(dest_dir.exists(), "test directory should be copied");
    assert!(dest_dir.join("file").exists(), "test/file should be copied");

    // Verify directory permissions are preserved (0700, not default 0755)
    let dest_mode = fs::metadata(&dest_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        dest_mode, 0o700,
        "Directory permissions should be preserved (expected 0700, got {dest_mode:04o})"
    );

    // Also verify read-only directories (0o555) are handled correctly.
    // Permissions must be set AFTER copying contents, otherwise the destination
    // becomes read-only before files are copied into it.
    let readonly_dir = repo.root_path().join("readonly");
    fs::create_dir_all(&readonly_dir).unwrap();
    fs::write(readonly_dir.join("data"), "content").unwrap();
    fs::set_permissions(&readonly_dir, fs::Permissions::from_mode(0o555)).unwrap();
    fs::write(repo.root_path().join(".gitignore"), "test\nreadonly\n").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    let dest_readonly = feature_path.join("readonly");
    assert!(
        output.status.success(),
        "copy-ignored should handle read-only source dirs: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Check permissions BEFORE restoring for cleanup
    let dest_readonly_mode = fs::metadata(&dest_readonly).unwrap().permissions().mode() & 0o777;
    // Restore for cleanup
    fs::set_permissions(&readonly_dir, fs::Permissions::from_mode(0o755)).unwrap();
    if dest_readonly.exists() {
        fs::set_permissions(&dest_readonly, fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_eq!(
        dest_readonly_mode, 0o555,
        "Read-only directory permissions should be preserved (expected 0555, got {dest_readonly_mode:04o})"
    );
}

/// Test that file executable permissions are preserved during copy (GitHub issue #1936)
///
/// When copying gitignored files, the destination files should have the same
/// permissions as the source files. For example, a file with mode 0755 (executable)
/// should not become 0644 in the destination.
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_preserves_file_executable_permissions(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let feature_path = repo.add_worktree("feature");

    // Create an ignored directory with an executable file (simulates node_modules binaries)
    let bin_dir = repo.root_path().join("node_modules/.bin");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::write(bin_dir.join("playwright"), "#!/bin/sh\necho playwright").unwrap();
    fs::set_permissions(
        bin_dir.join("playwright"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    // Also create a non-executable file for comparison. Set its mode explicitly:
    // the mode `fs::write` creates depends on the umask (0664 under 002).
    fs::write(bin_dir.join("config.json"), r#"{"key": "value"}"#).unwrap();
    fs::set_permissions(
        bin_dir.join("config.json"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();

    // Create a top-level ignored executable file (exercises the individual file copy
    // path in step/copy_ignored.rs, separate from the recursive directory copy in copy.rs)
    fs::write(
        repo.root_path().join("run-tests.sh"),
        "#!/bin/sh\necho running tests",
    )
    .unwrap();
    fs::set_permissions(
        repo.root_path().join("run-tests.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    // Add to .gitignore
    fs::write(
        repo.root_path().join(".gitignore"),
        "node_modules\nrun-tests.sh\n",
    )
    .unwrap();

    // Run copy-ignored
    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "copy-ignored should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify executable file inside directory was copied with permissions preserved
    // (exercises copy.rs copy_dir_recursive path)
    let dest_exec = feature_path.join("node_modules/.bin/playwright");
    assert!(dest_exec.exists(), "executable file should be copied");
    let dest_mode = fs::metadata(&dest_exec).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        dest_mode, 0o755,
        "Executable file permissions should be preserved (expected 0755, got {dest_mode:04o})"
    );

    // Verify non-executable file retains its permissions too
    let dest_config = feature_path.join("node_modules/.bin/config.json");
    assert!(dest_config.exists(), "non-executable file should be copied");
    let config_mode = fs::metadata(&dest_config).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        config_mode, 0o644,
        "Non-executable file permissions should be preserved (expected 0644, got {config_mode:04o})"
    );

    // Verify top-level executable file was copied with permissions preserved
    // (exercises step/copy_ignored.rs individual file copy path)
    let dest_script = feature_path.join("run-tests.sh");
    assert!(
        dest_script.exists(),
        "top-level executable should be copied"
    );
    let script_mode = fs::metadata(&dest_script).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        script_mode, 0o755,
        "Top-level executable permissions should be preserved (expected 0755, got {script_mode:04o})"
    );
}

/// Test that VCS metadata directories are excluded from copy-ignored (GitHub issue #1249)
///
/// VCS metadata directories like `.jj` (Jujutsu), `.hg` (Mercurial) contain internal
/// state tied to a specific working directory. Copying them between worktrees breaks
/// the colocated VCS.
#[rstest]
fn test_copy_ignored_skips_vcs_metadata_dirs(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create VCS metadata directories that are gitignored
    let jj_dir = repo.root_path().join(".jj");
    fs::create_dir_all(jj_dir.join("repo")).unwrap();
    fs::write(jj_dir.join("repo/store"), "jj internal state").unwrap();

    let hg_dir = repo.root_path().join(".hg");
    fs::create_dir_all(&hg_dir).unwrap();
    fs::write(hg_dir.join("dirstate"), "hg internal state").unwrap();

    // Also create a regular ignored file that SHOULD be copied
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();

    fs::write(repo.root_path().join(".gitignore"), ".jj/\n.hg/\n.env\n").unwrap();

    // Run copy-ignored
    run_copy_ignored(&repo, &feature_path);

    // Verify: .env was copied (regular ignored file)
    assert!(
        feature_path.join(".env").exists(),
        ".env should be copied to destination"
    );

    // Verify: .jj was NOT copied (VCS metadata)
    assert!(
        !feature_path.join(".jj").exists(),
        ".jj directory should NOT be copied (VCS metadata)"
    );

    // Verify: .hg was NOT copied (VCS metadata)
    assert!(
        !feature_path.join(".hg").exists(),
        ".hg directory should NOT be copied (VCS metadata)"
    );
}

/// Test that worktrees nested inside the source are not copied (GitHub issue #641)
///
/// When worktree-path is configured to place worktrees inside the primary worktree
/// (e.g., `.worktrees/{{ branch | sanitize }}`), copy-ignored should NOT copy
/// those nested worktrees, as this would cause recursive copying.
#[rstest]
fn test_copy_ignored_skips_nested_worktrees(mut repo: TestRepo) {
    // Create a .worktrees directory inside the main repo (simulating worktree-path = ".worktrees/...")
    let nested_worktrees_dir = repo.root_path().join(".worktrees");
    fs::create_dir_all(&nested_worktrees_dir).unwrap();

    // Create a worktree inside .worktrees/ using raw git commands
    let nested_worktree_path = nested_worktrees_dir.join("feature-nested");
    repo.git_command()
        .args([
            "worktree",
            "add",
            "-b",
            "feature-nested",
            nested_worktree_path.to_str().unwrap(),
        ])
        .run()
        .unwrap();

    // Add .worktrees to .gitignore (typical for this setup)
    fs::write(repo.root_path().join(".gitignore"), ".worktrees/\n").unwrap();

    // Also create a regular ignored file that SHOULD be copied
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".worktrees/\n.env\n").unwrap();

    // Create another worktree (outside the main repo, using default path)
    let dest_path = repo.add_worktree("destination");

    // Run copy-ignored
    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored"],
        Some(&dest_path),
    ));

    // Verify: .env was copied (regular ignored file)
    assert!(
        dest_path.join(".env").exists(),
        ".env should be copied to destination"
    );

    // Verify: .worktrees was NOT copied (contains a worktree)
    assert!(
        !dest_path.join(".worktrees").exists(),
        ".worktrees directory should NOT be copied (contains nested worktree)"
    );
}

/// Regression test for EMFILE ("too many open files") when copying many ignored
/// directories concurrently. The fix ensures step_copy_ignored creates a single
/// shared thread pool that copy_dir_recursive reuses, rather than each directory
/// spawning its own pool.
#[rstest]
fn test_copy_ignored_many_directories_no_emfile(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    // Create enough ignored directories to trigger concurrent pool pressure.
    // 200 directories × 10 files = 2000 files exercises the parallel copy path.
    let mut gitignore_entries = String::new();
    let mut worktreeinclude_entries = String::new();
    for i in 0..200 {
        let dir_name = format!("ignored-dir-{i}/");
        let dir = repo.root_path().join(format!("ignored-dir-{i}"));
        fs::create_dir_all(&dir).unwrap();
        for j in 0..10 {
            fs::write(
                dir.join(format!("file-{j}.txt")),
                format!("content {i}-{j}"),
            )
            .unwrap();
        }
        gitignore_entries.push_str(&dir_name);
        gitignore_entries.push('\n');
        worktreeinclude_entries.push_str(&dir_name);
        worktreeinclude_entries.push('\n');
    }
    fs::write(repo.root_path().join(".gitignore"), &gitignore_entries).unwrap();
    fs::write(
        repo.root_path().join(".worktreeinclude"),
        &worktreeinclude_entries,
    )
    .unwrap();

    run_copy_ignored(&repo, &feature_path);

    // Spot-check a sample of copied directories
    for i in [0, 99, 199] {
        for j in [0, 5, 9] {
            let dst_file = feature_path.join(format!("ignored-dir-{i}/file-{j}.txt"));
            assert!(
                dst_file.exists(),
                "ignored-dir-{i}/file-{j}.txt should be copied"
            );
            assert_eq!(
                fs::read_to_string(&dst_file).unwrap(),
                format!("content {i}-{j}"),
                "ignored-dir-{i}/file-{j}.txt content should match"
            );
        }
    }
}

/// `copy-ignored --dry-run --format=json` lists planned entries instead of copying.
#[rstest]
fn test_copy_ignored_dry_run_json(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--dry-run", "--format=json"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");

    assert_eq!(parsed["outcome"], "planned");
    assert_eq!(parsed["dry_run"], true);
    let entries = parsed["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["path"], ".env");
    assert_eq!(entries[0]["kind"], "file");

    // A plan says what would be copied, so it carries none of the four result
    // counts — the same shape whether or not anything matched. Two early
    // returns reach `planned` with an empty entry list and this path reaches it
    // with a full one, so both are checked; a count appearing in either would
    // make `jq '.reflinked + .written'` null on one plan and a number on
    // another.
    for key in ["files", "bytes", "reflinked", "written"] {
        assert!(parsed[key].is_null(), "populated plan carries {key}");
    }

    fs::remove_file(repo.root_path().join(".worktreeinclude")).unwrap();
    let output = repo
        .wt_command()
        .args([
            "step",
            "copy-ignored",
            "--dry-run",
            "--require-include",
            "--format=json",
        ])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(output.status.success());
    let empty: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid JSON");
    assert_eq!(empty["outcome"], "planned");
    assert_eq!(empty["entries"].as_array().expect("entries array").len(), 0);
    for key in ["files", "bytes", "reflinked", "written"] {
        assert!(empty[key].is_null(), "empty plan carries {key}");
    }

    // Dry run did not copy
    assert!(!feature_path.join(".env").exists());
}

/// `copy-ignored --format=json` after execution emits file/byte counts.
#[rstest]
fn test_copy_ignored_json_summary(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--format=json"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");

    assert_eq!(parsed["outcome"], "copied");
    assert_eq!(parsed["dry_run"], false);
    assert_eq!(parsed["files"], 1);
    // .env content "SECRET=value" is 12 bytes
    assert_eq!(parsed["bytes"], 12);
    // The disk-cost split. Which side the file lands on is the runner's
    // filesystem talking, so the assertion is the invariant that holds on all
    // of them: the two halves account for every copied file, since this tree
    // has no symlinks.
    let reflinked = parsed["reflinked"].as_u64().expect("reflinked count");
    let written = parsed["written"].as_u64().expect("written count");
    assert_eq!(reflinked + written, 1);
    let entries = parsed["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["path"], ".env");
    assert!(feature_path.join(".env").exists());
}

/// `copy-ignored --format=json` reports `same_worktree` when source and
/// destination resolve to the same path, with empty entries.
#[rstest]
fn test_copy_ignored_same_worktree_json(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    let output = repo
        .wt_command()
        .args([
            "step",
            "copy-ignored",
            "--from=feature",
            "--to=feature",
            "--format=json",
        ])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "copy-ignored same-worktree should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");

    assert_eq!(parsed["outcome"], "same_worktree");
    assert_eq!(parsed["files"], 0);
    assert_eq!(parsed["bytes"], 0);
    // Every payload reporting a result carries all four counts, so a consumer
    // never has to branch on a key's presence.
    assert_eq!(parsed["reflinked"], 0);
    assert_eq!(parsed["written"], 0);
    assert_eq!(
        parsed["entries"].as_array().expect("entries array").len(),
        0
    );
}

/// `copy-ignored --format=json` reports `copied` with zero counts when no
/// ignored files match — distinct from the same-worktree case.
#[rstest]
fn test_copy_ignored_no_matches_json(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    // No .gitignore / .worktreeinclude — nothing to copy.

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--format=json"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "copy-ignored should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");

    assert_eq!(parsed["outcome"], "copied");
    assert_eq!(parsed["dry_run"], false);
    assert_eq!(parsed["files"], 0);
    assert_eq!(parsed["bytes"], 0);
    assert_eq!(parsed["reflinked"], 0);
    assert_eq!(parsed["written"], 0);
    assert_eq!(
        parsed["entries"].as_array().expect("entries array").len(),
        0
    );
}

// ============================================================================
// --require-include flag
// ============================================================================

/// `--require-include` with no `.worktreeinclude` copies nothing and explains
/// why (text mode). The recovery hint names the flag to drop, not a config key.
#[rstest]
fn test_copy_ignored_require_include_gates_and_hint(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--require-include"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "copy-ignored should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--require-include"),
        "stderr should explain the --require-include gate: {stderr}"
    );
    assert!(
        !feature_path.join(".env").exists(),
        "--require-include with no .worktreeinclude copies nothing"
    );
}

/// The `--require-include` gate surfaces a machine-readable `reason` in JSON mode.
#[rstest]
fn test_copy_ignored_require_include_json_reason(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--require-include", "--format=json"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(output.status.success());
    let parsed: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid JSON");
    assert_eq!(parsed["reason"], "require-include-no-worktreeinclude");
    assert_eq!(parsed["files"], 0);
    assert_eq!(parsed["reflinked"], 0);
    assert_eq!(parsed["written"], 0);
    assert!(!feature_path.join(".env").exists());
}

/// With `.worktreeinclude` present, `--require-include` does not gate — matching
/// files copy as usual (the flag doesn't bypass the include filter).
#[rstest]
fn test_copy_ignored_require_include_with_worktreeinclude(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), ".env\n").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--require-include"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        feature_path.join(".env").exists(),
        ".env should copy when --require-include is set and .worktreeinclude matches it"
    );
}

/// The gate checks the SOURCE worktree for `.worktreeinclude`, not the
/// destination. Here only the destination has the file.
#[rstest]
fn test_copy_ignored_require_include_checks_source(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    // `.worktreeinclude` in the DESTINATION only — source (main) lacks it.
    fs::write(feature_path.join(".worktreeinclude"), ".env\n").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--require-include"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        !feature_path.join(".env").exists(),
        "source has no .worktreeinclude — gate fires regardless of destination"
    );
}

/// An empty `.worktreeinclude` is present (gate passes) but matches nothing,
/// so nothing copies — distinct from the missing-file gate case.
#[rstest]
fn test_copy_ignored_require_include_empty_worktreeinclude(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    fs::write(repo.root_path().join(".worktreeinclude"), "").unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--require-include"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        !feature_path.join(".env").exists(),
        "empty .worktreeinclude matches nothing — nothing copied"
    );
}

/// Inside a background hook pipeline, copy-ignored lowers its own priority.
/// The helper it spawns for that goes through `shell_exec::Cmd`, so it shows
/// up in the `-vv` trace like every other subprocess.
#[rstest]
#[cfg(unix)]
fn test_copy_ignored_background_priority_helper_is_traced(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");

    let output = repo
        .wt_command()
        .args(["-vv", "step", "copy-ignored"])
        .current_dir(&feature_path)
        .env("WORKTRUNK_FOREGROUND", "-1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "copy-ignored should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let helper = if cfg!(target_os = "macos") {
        "/usr/sbin/taskpolicy -b -p"
    } else {
        "renice -n 19 -p"
    };
    let trace_log =
        crate::common::resolve_git_common_dir(repo.root_path()).join("wt/logs/trace.log");
    let trace = fs::read_to_string(&trace_log).unwrap();
    assert!(
        trace.contains(helper),
        "the priority helper should appear in the -vv trace. trace.log: {trace}"
    );
}

// ============================================================================
// [step.copy-ignored] reflink-only config
// ============================================================================

/// `[step.copy-ignored] reflink-only = true` skips copying with a clear
/// explanation and hint when the filesystem does not support copy-on-write
/// reflinks.
#[rstest]
fn test_copy_ignored_reflink_only_skips_when_unsupported(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    repo.write_test_config("[step.copy-ignored]\nreflink-only = true\n");

    assert_cmd_snapshot!(pin_reflink(
        make_snapshot_cmd(&repo, "step", &["copy-ignored"], Some(&feature_path)),
        false,
    ));
    assert!(
        !feature_path.join(".env").exists(),
        "reflink-only must not copy when reflinks are unsupported"
    );
}

/// `--config-set step.copy-ignored.reflink-only=true --format=json` emits
/// `reason: "reflink-only-unsupported"` with zeroed result counts on live runs
/// and no counts on `--dry-run`.
#[rstest]
fn test_copy_ignored_reflink_only_json_reason_live_and_dry_run(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();

    let live = pin_reflink(repo.wt_command(), false)
        .args([
            "step",
            "copy-ignored",
            "--config-set",
            "step.copy-ignored.reflink-only=true",
            "--format=json",
        ])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(live.status.success());
    let parsed: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&live.stdout)).expect("valid JSON");
    assert_eq!(parsed["outcome"], "copied");
    assert_eq!(parsed["dry_run"], false);
    assert_eq!(parsed["reason"], "reflink-only-unsupported");
    assert_eq!(parsed["entries"].as_array().unwrap().len(), 0);
    for key in ["files", "bytes", "reflinked", "written"] {
        assert_eq!(parsed[key], 0, "live skipped payload should zero {key}");
    }

    let plan = pin_reflink(repo.wt_command(), false)
        .args([
            "step",
            "copy-ignored",
            "--config-set",
            "step.copy-ignored.reflink-only=true",
            "--dry-run",
            "--format=json",
        ])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(plan.status.success());
    let planned: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&plan.stdout)).expect("valid JSON");
    assert_eq!(planned["outcome"], "planned");
    assert_eq!(planned["dry_run"], true);
    assert_eq!(planned["reason"], "reflink-only-unsupported");
    assert_eq!(planned["entries"].as_array().unwrap().len(), 0);
    for key in ["files", "bytes", "reflinked", "written"] {
        assert!(planned[key].is_null(), "dry-run plan must not carry {key}");
    }
    assert!(!feature_path.join(".env").exists());
}

/// When reflinks are supported, `reflink-only = true` copies matching files
/// and directories normally, including replacing existing files with `--force`.
#[rstest]
fn test_copy_ignored_reflink_only_copies_when_supported(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::create_dir_all(repo.root_path().join("cache")).unwrap();
    fs::write(repo.root_path().join("cache/blob"), "data").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\ncache/\n").unwrap();
    repo.write_test_config("[step.copy-ignored]\nreflink-only = true\n");

    let output = pin_reflink(repo.wt_command(), true)
        .args(["step", "copy-ignored", "--format=json"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "copy-ignored with reflink-only should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid JSON");
    assert_eq!(parsed["outcome"], "copied");
    assert_eq!(parsed["files"], 2);
    assert_eq!(parsed["reflinked"], 2);
    assert_eq!(parsed["written"], 0);
    assert!(parsed["reason"].is_null());
    assert!(feature_path.join(".env").exists());
    assert!(feature_path.join("cache/blob").exists());

    // `--force` replaces an existing file via sibling temp file + atomic persist.
    fs::write(repo.root_path().join(".env"), "SECRET=updated").unwrap();
    let forced = pin_reflink(repo.wt_command(), true)
        .args(["step", "copy-ignored", "--force", "--format=json"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        forced.status.success(),
        "copy-ignored --force with reflink-only should succeed: {}",
        String::from_utf8_lossy(&forced.stderr)
    );
    assert_eq!(
        fs::read_to_string(feature_path.join(".env")).unwrap(),
        "SECRET=updated"
    );
}

/// Project config (`.config/wt.toml`) can enable `reflink-only = true`, and
/// user config or `--config-set` overrides it in either direction.
#[rstest]
fn test_copy_ignored_reflink_only_precedence_project_user_and_config_set(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();

    // Project config turns reflink-only on; user config leaves it unset -> skipped.
    let project_on = "[step.copy-ignored]\nreflink-only = true\n";
    repo.write_project_config(project_on);
    write_worktree_project_config(&feature_path, project_on);
    let skipped = pin_reflink(repo.wt_command(), false)
        .args(["step", "copy-ignored", "--format=json"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(skipped.status.success());
    let parsed: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&skipped.stdout)).expect("valid JSON");
    assert_eq!(parsed["reason"], "reflink-only-unsupported");
    assert!(!feature_path.join(".env").exists());

    // `--config-set step.copy-ignored.reflink-only=false` overrides project config -> copies in full.
    let overridden = pin_reflink(repo.wt_command(), false)
        .args([
            "step",
            "copy-ignored",
            "--config-set",
            "step.copy-ignored.reflink-only=false",
            "--format=json",
        ])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(overridden.status.success());
    let parsed: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&overridden.stdout)).expect("valid JSON");
    assert!(parsed["reason"].is_null());
    assert_eq!(parsed["files"], 1);
    assert!(feature_path.join(".env").exists());
    fs::remove_file(feature_path.join(".env")).unwrap();

    // Project config sets false, user config sets true -> user config wins and skips.
    let project_off = "[step.copy-ignored]\nreflink-only = false\n";
    repo.write_project_config(project_off);
    write_worktree_project_config(&feature_path, project_off);
    repo.write_test_config("[step.copy-ignored]\nreflink-only = true\n");
    let user_wins = pin_reflink(repo.wt_command(), false)
        .args(["step", "copy-ignored", "--format=json"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(user_wins.status.success());
    let parsed: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&user_wins.stdout)).expect("valid JSON");
    assert_eq!(parsed["reason"], "reflink-only-unsupported");
    assert!(!feature_path.join(".env").exists());
}

/// `--dry-run` with `reflink-only = true` never creates or removes probe files
/// in either worktree: both worktree roots are set read-only (`0o555`) before
/// running the real host probe (no `WORKTRUNK_TEST_REFLINK`).
#[cfg(unix)]
#[rstest]
fn test_copy_ignored_reflink_only_dry_run_is_read_only(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();
    repo.write_test_config("[step.copy-ignored]\nreflink-only = true\n");

    let src_root = repo.root_path().to_path_buf();
    fs::set_permissions(&src_root, fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(&feature_path, fs::Permissions::from_mode(0o555)).unwrap();

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--dry-run", "--format=json"])
        .current_dir(&feature_path)
        .output()
        .unwrap();

    // Restore permissions before asserting so tempdir cleanup always succeeds.
    fs::set_permissions(&src_root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&feature_path, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(
        output.status.success(),
        "--dry-run with reflink-only must succeed on read-only worktrees: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid JSON");
    assert_eq!(parsed["outcome"], "planned");
    assert_eq!(parsed["dry_run"], true);
    assert!(!feature_path.join(".env").exists());
}

/// End-to-end without `WORKTRUNK_TEST_REFLINK`: exercises the real filesystem
/// probe on the host runner and asserts the platform-independent invariant.
#[rstest]
fn test_copy_ignored_reflink_only_real_probe_invariant(mut repo: TestRepo) {
    let feature_path = repo.add_worktree("feature");
    fs::write(repo.root_path().join(".env"), "SECRET=value").unwrap();
    fs::write(repo.root_path().join(".gitignore"), ".env\n").unwrap();

    let output = repo
        .wt_command()
        .args([
            "step",
            "copy-ignored",
            "--config-set",
            "step.copy-ignored.reflink-only=true",
            "--format=json",
        ])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "real-probe reflink-only should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("valid JSON");
    assert_eq!(parsed["written"], 0, "reflink-only must never write bytes");
    if parsed["reason"] == "reflink-only-unsupported" {
        assert_eq!(parsed["files"], 0);
        assert!(!feature_path.join(".env").exists());
    } else {
        assert_eq!(parsed["files"], 1);
        assert_eq!(parsed["reflinked"], 1);
        assert!(feature_path.join(".env").exists());
    }
}

/// Fixture for `step.copy-ignored.include`: `.env` and `target/` are both
/// ignored, `tracked.txt` is not, and `.worktreeinclude` selects only `.env`.
fn setup_copy_ignored_include_fixture(repo: &mut TestRepo) -> PathBuf {
    let feature_path = repo.add_worktree("feature");
    let root = repo.root_path();
    fs::create_dir_all(root.join("target/debug")).unwrap();
    fs::write(root.join("target/debug/app"), "binary").unwrap();
    fs::write(root.join(".env"), "SECRET=value").unwrap();
    fs::write(root.join("notes.txt"), "not ignored").unwrap();
    fs::write(root.join(".gitignore"), ".env\ntarget/\n").unwrap();
    fs::write(root.join(".worktreeinclude"), ".env\n").unwrap();
    feature_path
}

/// A configured `include` is used in place of `.worktreeinclude`, not beside
/// it, and still copies only gitignored paths.
#[rstest]
fn test_copy_ignored_include_replaces_worktreeinclude(mut repo: TestRepo) {
    let feature_path = setup_copy_ignored_include_fixture(&mut repo);
    let config = "[step.copy-ignored]\ninclude = [\"target/\", \"notes.txt\"]\n";
    repo.write_project_config(config);
    write_worktree_project_config(&feature_path, config);

    run_copy_ignored(&repo, &feature_path);

    assert!(feature_path.join("target/debug/app").exists());
    assert!(
        !feature_path.join(".env").exists(),
        ".worktreeinclude is not read when include is set"
    );
    assert!(
        !feature_path.join("notes.txt").exists(),
        "a path include names must still be gitignored"
    );
}

/// The most specific `include` wins: user config replaces project config, and
/// `--config-set` replaces both, so a single run can narrow the selection.
#[rstest]
fn test_copy_ignored_include_most_specific_wins(mut repo: TestRepo) {
    let feature_path = setup_copy_ignored_include_fixture(&mut repo);
    let project = "[step.copy-ignored]\ninclude = [\".env\", \"target/\"]\n";
    repo.write_project_config(project);
    write_worktree_project_config(&feature_path, project);
    repo.write_test_config("[step.copy-ignored]\ninclude = [\"target/\"]\n");

    run_copy_ignored(&repo, &feature_path);
    assert!(feature_path.join("target/debug/app").exists());
    assert!(
        !feature_path.join(".env").exists(),
        "user include replaces the project's list"
    );

    fs::remove_dir_all(feature_path.join("target")).unwrap();
    let output = repo
        .wt_command()
        .args([
            "--config-set",
            r#"step.copy-ignored.include=[".env"]"#,
            "step",
            "copy-ignored",
        ])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(feature_path.join(".env").exists());
    assert!(
        !feature_path.join("target").exists(),
        "--config-set replaces the configured include"
    );
}

/// `include = []` selects nothing rather than falling back to
/// `.worktreeinclude` or to everything, and the empty result points at the
/// configured selection.
#[rstest]
fn test_copy_ignored_include_empty_selects_nothing(mut repo: TestRepo) {
    let feature_path = setup_copy_ignored_include_fixture(&mut repo);
    repo.write_test_config("[step.copy-ignored]\ninclude = []\n");

    assert_cmd_snapshot!(snapshot_cmd(
        &repo,
        "step",
        &["copy-ignored"],
        Some(&feature_path),
    ));
    assert!(!feature_path.join(".env").exists());
    assert!(!feature_path.join("target").exists());
}

/// A configured `include` satisfies `--require-include` without a
/// `.worktreeinclude`, and a path-naming pattern reaches inside a wholly
/// ignored directory as it does from the file.
#[rstest]
fn test_copy_ignored_include_satisfies_require_include(mut repo: TestRepo) {
    let feature_path = setup_copy_ignored_include_fixture(&mut repo);
    fs::remove_file(repo.root_path().join(".worktreeinclude")).unwrap();
    repo.write_test_config("[step.copy-ignored]\ninclude = [\"target/debug/\"]\n");

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored", "--require-include"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(feature_path.join("target/debug/app").exists());
    assert!(!feature_path.join(".env").exists());
}

/// A pattern containing a line break would turn into two patterns in the file
/// git reads, so it is rejected and nothing copies.
#[rstest]
fn test_copy_ignored_include_rejects_line_break(mut repo: TestRepo) {
    let feature_path = setup_copy_ignored_include_fixture(&mut repo);
    repo.write_test_config("[step.copy-ignored]\ninclude = [\".env\\ntarget/\"]\n");

    let output = repo
        .wt_command()
        .args(["step", "copy-ignored"])
        .current_dir(&feature_path)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains(r#"Invalid [step.copy-ignored].include pattern ".env\ntarget/""#),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!feature_path.join(".env").exists());
    assert!(!feature_path.join("target").exists());
}
