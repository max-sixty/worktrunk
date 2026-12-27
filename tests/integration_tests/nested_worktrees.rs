//! Linked worktrees kept inside another worktree, as `worktree-path =
//! ".worktrees/{{ branch | sanitize }}"` places them without a gitignore entry.
//! Git lists each one as an untracked embedded repository.

use std::fs;
use std::path::PathBuf;

use ansi_str::AnsiStr;
use rstest::rstest;

use crate::common::{TestRepo, repo};

/// A worktree under `.worktrees/` in the primary worktree, whose name would
/// match nothing as a glob.
fn nest(repo: &mut TestRepo) -> PathBuf {
    let path = repo.root_path().join(".worktrees/w[1]");
    let nested = repo.add_worktree_at_path("nested", &path);
    assert_eq!(
        repo.git_output(&["status", "--porcelain"]),
        "?? .worktrees/"
    );
    nested
}

/// Run `wt` in the primary worktree and return its exit code, stdout and stderr.
fn wt(repo: &TestRepo, args: &[&str]) -> (Option<i32>, String, String) {
    let output = repo
        .wt_command()
        .args(args)
        // Would disable the pathspecs that leave the worktree out.
        .env("GIT_LITERAL_PATHSPECS", "1")
        .output()
        .unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).ansi_strip().into_owned();
    (
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr),
    )
}

fn committed_paths(repo: &TestRepo, rev: &str) -> Vec<String> {
    repo.git_output(&["ls-tree", "-r", "--name-only", rev])
        .lines()
        .map(String::from)
        .collect()
}

#[rstest]
fn test_commit_leaves_out_nested_worktree(mut repo: TestRepo) {
    nest(&mut repo);
    fs::write(repo.root_path().join(".worktrees/notes.txt"), "notes").unwrap();

    let (code, preview, _) = wt(&repo, &["step", "commit", "--dry-run"]);
    assert_eq!(code, Some(0));
    assert!(preview.contains(".worktrees/notes.txt"), "{preview}");
    assert!(!preview.contains("w[1]"), "{preview}");

    let (code, _, stderr) = wt(&repo, &["step", "commit"]);
    assert_eq!(code, Some(0), "{stderr}");
    let paths = committed_paths(&repo, "HEAD");
    assert!(paths.contains(&".worktrees/notes.txt".into()), "{paths:?}");
    assert!(!paths.iter().any(|path| path.contains("w[1]")), "{paths:?}");

    let (code, _, stderr) = wt(&repo, &["step", "commit"]);
    assert_eq!(code, Some(2), "{stderr}");
    insta::assert_snapshot!(stderr, @"✗ Nothing to commit");
}

#[rstest]
#[case::commit(&["merge"])]
#[case::no_commit(&["merge", "--no-commit"])]
fn test_merge_leaves_out_nested_worktree(mut repo: TestRepo, #[case] args: &[&str]) {
    let nested = nest(&mut repo);
    repo.run_git(&["switch", "--quiet", "--create", "topic"]);
    fs::write(repo.root_path().join("topic.txt"), "topic").unwrap();
    repo.run_git(&["add", "topic.txt"]);
    repo.run_git(&["commit", "--quiet", "--message", "topic"]);

    let (code, _, stderr) = wt(&repo, args);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(!stderr.contains(".worktrees"), "{stderr}");
    let paths = committed_paths(&repo, "main");
    assert!(paths.contains(&"topic.txt".into()), "{paths:?}");
    assert!(!paths.iter().any(|path| path.contains("w[1]")), "{paths:?}");
    assert!(nested.join(".git").exists());
}

#[rstest]
fn test_nested_worktree_is_not_a_change(mut repo: TestRepo) {
    nest(&mut repo);

    let (_, json, stderr) = wt(&repo, &["list", "--format=json"]);
    let json: serde_json::Value = serde_json::from_str(&json).expect(&stderr);
    let main = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["branch"] == "main")
        .unwrap();
    assert_eq!(main["worktree"]["changes"]["untracked"], false, "{main:#}");

    // With another untracked file, only that file counts.
    fs::write(repo.root_path().join("notes.txt"), "one\ntwo\n").unwrap();
    let (code, diff, stderr) = wt(&repo, &["step", "diff", "--", "--stat"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(diff.contains("notes.txt"), "{diff}");
    assert!(!diff.contains(".worktrees"), "{diff}");
    fs::remove_file(repo.root_path().join("notes.txt")).unwrap();

    let (code, _, stderr) = wt(&repo, &["step", "promote", "nested"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(repo.current_branch(), "nested");
}

/// Removing a worktree takes along any worktree inside it, so an untracked one
/// needs `--force`, which names it with whatever else is discarded.
#[rstest]
#[case::nested_only(false, "?? inner/")]
#[case::other_changes(true, "?? inner/\n  ?? notes.txt")]
fn test_remove_needs_force_over_nested_worktree(
    mut repo: TestRepo,
    #[case] other_changes: bool,
    #[case] listed: &str,
) {
    let outer = repo.add_worktree("outer");
    let inner = repo.add_worktree_at_path("inner", &outer.join("inner"));
    fs::write(inner.join("work.txt"), "work").unwrap();
    if other_changes {
        fs::write(outer.join("notes.txt"), "notes").unwrap();
    }

    let (code, _, stderr) = wt(&repo, &["remove", "outer"]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("?? inner/"), "{stderr}");
    assert!(inner.join(".git").exists());

    let (code, _, stderr) = wt(&repo, &["remove", "outer", "--force", "--foreground"]);
    assert_eq!(code, Some(0), "{stderr}");
    let warning = format!("▲ Discarding uncommitted changes (--force):\n  {listed}\n");
    assert!(stderr.contains(&warning), "{stderr}");
    assert!(!outer.exists());
}

/// Git refuses to add when an exclusion names an ignored path.
#[rstest]
fn test_ignored_nested_worktree(mut repo: TestRepo) {
    nest(&mut repo);
    fs::write(repo.root_path().join(".gitignore"), ".worktrees\n").unwrap();
    for args in [
        &["step", "commit", "--dry-run"][..],
        &["step", "diff", "--", "--stat"],
        &["step", "commit"],
    ] {
        let (code, _, stderr) = wt(&repo, args);
        assert_eq!(code, Some(0), "{args:?}: {stderr}");
    }
    assert!(committed_paths(&repo, "HEAD").contains(&".gitignore".into()));

    let outer = repo.add_worktree("outer");
    repo.add_worktree_at_path("inner", &outer.join(".worktrees/inner"));
    fs::write(outer.join("notes.txt"), "notes").unwrap();
    let (code, _, stderr) = wt(&repo, &["remove", "outer", "--force", "--foreground"]);
    assert_eq!(code, Some(0), "{stderr}");
}

/// Files where a registered worktree used to be are changes like any other, so
/// the `--force` backup holds them.
#[rstest]
fn test_files_in_place_of_nested_worktree(mut repo: TestRepo) {
    let outer = repo.add_worktree("outer");
    let inner = repo.add_worktree_at_path("inner", &outer.join("tools"));
    fs::rename(&inner, repo.root_path().parent().unwrap().join("moved")).unwrap();
    fs::create_dir(&inner).unwrap();
    fs::write(inner.join("build.sh"), "build").unwrap();

    let (code, _, stderr) = wt(&repo, &["remove", "outer", "--force", "--foreground"]);
    assert_eq!(code, Some(0), "{stderr}");
    let backup = committed_paths(&repo, "refs/wt-backup/outer");
    assert!(backup.contains(&"tools/build.sh".into()), "{backup:?}");
}

/// A gitlink that an earlier `wt` committed stays a change that `wt` can commit.
#[rstest]
fn test_recorded_nested_worktree_stays_tracked(mut repo: TestRepo) {
    let nested = nest(&mut repo);
    repo.run_git(&["add", "--all"]);
    repo.run_git(&["commit", "--quiet", "--message", "gitlink"]);
    repo.run_git_in(
        &nested,
        &["commit", "--quiet", "--allow-empty", "--message", "nested"],
    );
    fs::create_dir(repo.root_path().join("dir")).unwrap();
    fs::write(repo.root_path().join("dir/new.txt"), "new").unwrap();

    let (code, _, stderr) = wt(&repo, &["step", "commit"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(repo.git_output(&["status", "--porcelain"]), "");
}

/// The merge lands, and the worktree stays for the one inside it, which a hook
/// of the merge may have added.
#[rstest]
fn test_merge_preserves_worktree_holding_another(
    mut repo: TestRepo,
    #[values(false, true)] added_by_hook: bool,
) {
    let outer = repo.add_worktree_with_commit("outer", "outer.txt", "outer", "Add outer");
    let inner = outer.join("inner");
    if added_by_hook {
        repo.write_test_config(r#"pre-merge = "git worktree add -b inner inner""#);
    } else {
        repo.add_worktree_at_path("inner", &inner);
    }
    let output = repo
        .wt_command()
        .arg("merge")
        .current_dir(&outer)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("Worktree preserved (contains worktree @ inner)"),
        "{stderr}"
    );
    assert!(inner.join(".git").exists());
}

/// Git refuses a pathspec inside a submodule, where it doesn't list worktrees
/// as untracked either.
#[rstest]
fn test_commit_with_worktree_inside_submodule(mut repo: TestRepo) {
    let root = repo.root_path().to_path_buf();
    fs::create_dir(root.join("module")).unwrap();
    repo.run_git_in(&root.join("module"), &["init", "--quiet"]);
    repo.run_git_in(
        &root.join("module"),
        &["commit", "--quiet", "--allow-empty", "--message", "module"],
    );
    repo.run_git(&["add", "module"]);
    repo.run_git(&["commit", "--quiet", "--message", "module"]);
    repo.add_worktree_at_path("inner", &root.join("module/inner"));
    fs::write(root.join("notes.txt"), "notes").unwrap();

    let (code, _, stderr) = wt(&repo, &["step", "commit"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(committed_paths(&repo, "HEAD").contains(&"notes.txt".into()));
}

/// An unresolvable sibling worktree (symlink loop) must not abort read-only
/// status or commits in another worktree.
#[cfg(unix)]
#[rstest]
fn test_broken_sibling_worktree_does_not_block_commit(mut repo: TestRepo) {
    nest(&mut repo);
    let broken = repo.add_worktree("broken");
    let saved = repo.root_path().parent().unwrap().join("broken-saved");
    fs::rename(&broken, &saved).unwrap();
    std::os::unix::fs::symlink(&broken, &broken).unwrap();

    fs::write(repo.root_path().join("notes.txt"), "notes").unwrap();
    let (code, _, stderr) = wt(&repo, &["step", "commit"]);
    assert_eq!(code, Some(0), "{stderr}");
    let paths = committed_paths(&repo, "HEAD");
    assert!(paths.contains(&"notes.txt".into()), "{paths:?}");
    assert!(!paths.iter().any(|path| path.contains("w[1]")), "{paths:?}");
}
