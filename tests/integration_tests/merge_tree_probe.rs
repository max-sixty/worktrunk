//! `wt _merge-tree-probe`: the hidden supervisor that runs `git merge-tree`
//! and records its conflict bit before relaying git's result (#4585).

#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Stdio;
#[cfg(unix)]
use std::time::{Duration, Instant};

use crate::common::TestRepo;

/// `main` and `feature` both edit the middle line of `f.txt`.
fn conflicting_repo() -> (TestRepo, String, String) {
    let repo = TestRepo::with_initial_commit();
    let root = repo.root_path().to_path_buf();
    std::fs::write(root.join("f.txt"), "a\nb\nc\n").unwrap();
    repo.run_git(&["add", "f.txt"]);
    repo.run_git(&["commit", "-m", "base"]);
    repo.run_git(&["branch", "feature"]);
    std::fs::write(root.join("f.txt"), "a\nMAIN\nc\n").unwrap();
    repo.run_git(&["commit", "-am", "main"]);
    let main_sha = repo.git_output(&["rev-parse", "main"]);
    repo.run_git(&["checkout", "feature"]);
    std::fs::write(root.join("f.txt"), "a\nFEAT\nc\n").unwrap();
    repo.run_git(&["commit", "-am", "feature"]);
    repo.run_git(&["checkout", "main"]);
    let feature_sha = repo.git_output(&["rev-parse", "feature"]);
    (repo, main_sha, feature_sha)
}

fn cache_dir(repo: &TestRepo) -> PathBuf {
    repo.root_path().join(".git/wt/cache/merge-tree-conflicts")
}

/// The on-disk key is symmetric: sorted SHAs joined by `-`.
fn bit_path(repo: &TestRepo, a: &str, b: &str) -> PathBuf {
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    cache_dir(repo).join(format!("{lo}-{hi}.json"))
}

/// Route every merge through a shell merge driver.
#[cfg(unix)]
fn install_merge_driver(repo: &TestRepo, driver: &str) {
    repo.run_git(&["config", "merge.slow.driver", driver]);
    let info = repo.root_path().join(".git/info");
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(info.join("attributes"), "* merge=slow\n").unwrap();
}

#[cfg(unix)]
fn wait_for(path: &Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The supervisor relays git's exit status and stdout, and records the bit
/// under the cache pair it was given, which here differs from the commits.
#[test]
fn test_merge_tree_probe_records_bit_and_relays_result() {
    let (repo, main_sha, feature_sha) = conflicting_repo();
    let dir = cache_dir(&repo);

    let conflict = repo
        .wt_command()
        .arg("_merge-tree-probe")
        .arg(&dir)
        .args([&main_sha, &feature_sha, "aaaa", "bbbb"])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&conflict.stdout).contains("CONFLICT"));
    assert_eq!(
        std::fs::read_to_string(bit_path(&repo, "aaaa", "bbbb")).unwrap(),
        "true"
    );

    let clean = repo
        .wt_command()
        .arg("_merge-tree-probe")
        .arg(&dir)
        .args([&main_sha, &main_sha, &main_sha, &main_sha])
        .output()
        .unwrap();
    assert_eq!(clean.status.code(), Some(0));
    let tree = repo.git_output(&["rev-parse", "main^{tree}"]);
    assert_eq!(String::from_utf8_lossy(&clean.stdout).trim(), tree);
    assert_eq!(
        std::fs::read_to_string(bit_path(&repo, &main_sha, &main_sha)).unwrap(),
        "false"
    );

    // A git usage error (exit 129) records nothing and relays git's stderr.
    let error = repo
        .wt_command()
        .arg("_merge-tree-probe")
        .arg(&dir)
        .args(["--no-such-option", &main_sha, "cccc", "dddd"])
        .output()
        .unwrap();
    assert_eq!(error.status.code(), Some(129));
    assert!(!String::from_utf8_lossy(&error.stderr).is_empty());
    assert!(!bit_path(&repo, "cccc", "dddd").exists());

    let usage = repo
        .wt_command()
        .args(["_merge-tree-probe", "only-one"])
        .output()
        .unwrap();
    assert_eq!(usage.status.code(), Some(2));

    // Without git on PATH, the supervisor fails like a failed spawn would.
    let empty_path = crate::common::test_tempdir();
    let no_git = repo
        .wt_command()
        .arg("_merge-tree-probe")
        .arg(&dir)
        .args([&main_sha, &feature_sha, "eeee", "ffff"])
        .env("PATH", empty_path.path())
        .output()
        .unwrap();
    assert_eq!(no_git.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&no_git.stderr).contains("Failed to execute"));
    assert!(!bit_path(&repo, "eeee", "ffff").exists());
}

/// Cache keys become file names and git arguments, so they must be UTF-8.
#[cfg(unix)]
#[test]
fn test_merge_tree_probe_rejects_non_utf8_arguments() {
    use std::os::unix::ffi::OsStrExt;

    let (repo, main_sha, _) = conflicting_repo();
    let output = repo
        .wt_command()
        .arg("_merge-tree-probe")
        .arg(cache_dir(&repo))
        .args([&main_sha, &main_sha, &main_sha])
        .arg(std::ffi::OsStr::from_bytes(b"\xff"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
}

/// The #4585 case. The caller stops reading and exits while a merge driver is
/// still running. When the driver then writes to stderr, the caller's pipe has
/// no reader. Git's stderr is the supervisor's own pipe, so git finishes and
/// the bit is recorded anyway.
#[cfg(unix)]
#[test]
fn test_merge_tree_probe_records_bit_after_caller_is_gone() {
    let (repo, main_sha, feature_sha) = conflicting_repo();
    let scratch = crate::common::test_tempdir();
    let started = scratch.path().join("started");
    let release = scratch.path().join("release");
    install_merge_driver(
        &repo,
        &format!(
            "touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; echo driver progress >&2; exit 1",
            started.display(),
            release.display()
        ),
    );

    let mut child = repo
        .wt_command()
        .arg("_merge-tree-probe")
        .arg(cache_dir(&repo))
        .args([&main_sha, &feature_sha, &main_sha, &feature_sha])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for(&started, "the merge driver to start");
    // The caller is gone: nothing reads either pipe any more.
    drop(child.stdout.take());
    drop(child.stderr.take());
    std::fs::write(&release, "").unwrap();

    child.wait().unwrap();
    assert_eq!(
        std::fs::read_to_string(bit_path(&repo, &main_sha, &feature_sha)).unwrap(),
        "true"
    );
}

/// A git killed by a signal kills the supervisor with the same signal, so the
/// caller classifies the exit as it would a direct git spawn.
#[cfg(unix)]
#[test]
fn test_merge_tree_probe_relays_git_signal() {
    use std::os::unix::process::ExitStatusExt;

    let (repo, main_sha, feature_sha) = conflicting_repo();
    // The driver's parent is `git merge-tree`.
    install_merge_driver(&repo, "kill -TERM $PPID; sleep 5");

    let output = repo
        .wt_command()
        .arg("_merge-tree-probe")
        .arg(cache_dir(&repo))
        .args([&main_sha, &feature_sha, &main_sha, &feature_sha])
        .output()
        .unwrap();
    assert_eq!(output.status.signal(), Some(15));
    assert!(!bit_path(&repo, &main_sha, &feature_sha).exists());
}

/// End to end: `wt list` gives up on a slow probe at its deadline and exits.
/// The probe it left running still records the conflict bit.
#[cfg(unix)]
#[test]
fn test_list_abandoned_probe_records_bit() {
    let (repo, main_sha, feature_sha) = conflicting_repo();
    let worktree = repo.root_path().parent().unwrap().join("repo.feature");
    repo.run_git(&["worktree", "add", worktree.to_str().unwrap(), "feature"]);
    let scratch = crate::common::test_tempdir();
    let started = scratch.path().join("started");
    let release = scratch.path().join("release");
    install_merge_driver(
        &repo,
        &format!(
            "touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; echo driver progress >&2; exit 1",
            started.display(),
            release.display()
        ),
    );

    let output = repo
        .wt_command()
        .args(["--config-set", "list.timeout-ms = 1000", "list"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    wait_for(&started, "wt list to start the merge-tree probe");
    let bit = bit_path(&repo, &main_sha, &feature_sha);
    assert!(!bit.exists(), "the probe must still be running");

    std::fs::write(&release, "").unwrap();
    wait_for(&bit, "the abandoned probe to record its conflict bit");
    assert_eq!(std::fs::read_to_string(&bit).unwrap(), "true");
}
