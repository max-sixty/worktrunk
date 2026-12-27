//! `wt _merge-tree-probe`: the hidden supervisor that runs `git merge-tree`
//! and records its outcome before printing it (#4585).

use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Stdio;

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
    repo.root_path().join(".git/wt/cache/merge-tree")
}

fn record_path(repo: &TestRepo, a: &str, key: &str) -> PathBuf {
    cache_dir(repo).join(format!("{a}-{key}.json"))
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Route every merge through a shell merge driver.
#[cfg(unix)]
fn install_merge_driver(repo: &TestRepo, driver: &str) {
    repo.run_git(&["config", "merge.slow.driver", driver]);
    let info = repo.root_path().join(".git/info");
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(info.join("attributes"), "* merge=slow\n").unwrap();
}

/// The supervisor records the outcome under `(a, key)` and prints it, with a
/// clean merge's line counts only under `--count`. A failing git command's
/// status and stderr are relayed instead.
#[test]
fn test_merge_tree_probe_records_and_prints_outcome() {
    let (repo, main_sha, feature_sha) = conflicting_repo();
    let dir = cache_dir(&repo);

    let conflict = repo
        .wt_command()
        .arg("_merge-tree-probe")
        .arg(&dir)
        .args([&main_sha, &feature_sha, &feature_sha, "--count"])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(0));
    let recorded = read_json(&record_path(&repo, &main_sha, &feature_sha));
    assert_eq!(recorded, serde_json::json!("conflict"));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&conflict.stdout).unwrap(),
        recorded
    );

    // `main` merged with itself is `main`'s tree.
    let clean = repo
        .wt_command()
        .arg("_merge-tree-probe")
        .arg(&dir)
        .args([&main_sha, &main_sha, "bbbb"])
        .output()
        .unwrap();
    assert_eq!(clean.status.code(), Some(0));
    let tree = repo.git_output(&["rev-parse", "main^{tree}"]);
    assert_eq!(
        read_json(&record_path(&repo, &main_sha, "bbbb")),
        serde_json::json!({"clean": {"tree": tree, "diff": null}})
    );

    // A git usage error (exit 129) records nothing and relays git's stderr.
    let error = repo
        .wt_command()
        .arg("_merge-tree-probe")
        .arg(&dir)
        .args(["--no-such-option", &main_sha, "dddd"])
        .output()
        .unwrap();
    assert_eq!(error.status.code(), Some(129));
    assert!(!String::from_utf8_lossy(&error.stderr).is_empty());
    assert!(!record_path(&repo, "--no-such-option", "dddd").exists());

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
        .args([&main_sha, &feature_sha, "ffff"])
        .env("PATH", empty_path.path())
        .output()
        .unwrap();
    assert_eq!(no_git.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&no_git.stderr).contains("Failed to execute"));
    assert!(!record_path(&repo, &main_sha, "ffff").exists());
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
        .args([&main_sha, &main_sha])
        .arg(std::ffi::OsStr::from_bytes(b"\xff"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
}

/// The #4585 case. The caller stops reading and exits while a merge driver is
/// still running. When the driver then writes to stderr, the caller's pipe has
/// no reader. Git's stderr is the supervisor's own pipe, so git finishes and
/// the outcome is recorded anyway.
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
        .args([&main_sha, &feature_sha, &feature_sha])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    crate::common::wait_for_file(&started);
    // The caller is gone: nothing reads either pipe any more.
    drop(child.stdout.take());
    drop(child.stderr.take());
    std::fs::write(&release, "").unwrap();

    child.wait().unwrap();
    assert_eq!(
        read_json(&record_path(&repo, &main_sha, &feature_sha)),
        serde_json::json!("conflict")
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
        .args([&main_sha, &feature_sha, &feature_sha])
        .output()
        .unwrap();
    assert_eq!(output.status.signal(), Some(15));
    assert!(!record_path(&repo, &main_sha, &feature_sha).exists());
}

/// End to end: `wt list` gives up on a slow probe at its deadline and exits.
/// The probe it left running records the outcome, and the next `wt list`
/// answers every column that reads the merge (conflicts, integration, `^…±`)
/// from it without running the merge driver again. The driver resolves the
/// merge cleanly, as a structural merge driver such as mergiraf does, so
/// `^…±` shows the merged tree's counts (`+1 -0`), not the three-dot
/// fallback's (`+1 -1`). The timed-out list leaves its object database to the
/// probe, and the next list removes it once it is an hour old.
#[cfg(unix)]
#[test]
fn test_list_reuses_abandoned_probe() {
    let (repo, main_sha, feature_sha) = conflicting_repo();
    let worktree = repo.root_path().parent().unwrap().join("repo.feature");
    repo.run_git(&["worktree", "add", worktree.to_str().unwrap(), "feature"]);
    let scratch = crate::common::test_tempdir();
    let runs = scratch.path().join("runs");
    let release = scratch.path().join("release");
    let tmp = scratch.path().join("tmp");
    std::fs::create_dir(&tmp).unwrap();
    install_merge_driver(
        &repo,
        &format!(
            "echo run >> '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; printf 'a\\nMAIN\\nFEAT\\nc\\n' > %A",
            runs.display(),
            release.display()
        ),
    );

    // The budget starts before `wt list` spawns the probe, so it must outlast
    // that setup on a loaded runner: a deadline that fires first leaves no
    // probe running and the driver never starts. The driver blocks until
    // released, so the list always waits the full budget.
    let output = repo
        .wt_command()
        .args(["--config-set", "list.timeout-ms = 5000", "list"])
        .env("TMPDIR", &tmp)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    crate::common::wait_for_file(&runs);
    let record = record_path(&repo, &main_sha, &feature_sha);
    assert!(!record.exists(), "the probe must still be running");

    std::fs::write(&release, "").unwrap();
    // A record that exists may still be mid-write.
    crate::common::wait_for("the abandoned probe to record its outcome", || {
        std::fs::read_to_string(&record)
            .is_ok_and(|json| serde_json::from_str::<serde_json::Value>(&json).is_ok())
    });
    // The timed-out list left its object database behind for the probe. Age it
    // past the sweep's hour.
    let stores: Vec<_> = std::fs::read_dir(&tmp)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("worktrunk-list-objects-")
        })
        .collect();
    assert_eq!(stores.len(), 1, "{stores:?}");
    std::fs::File::open(&stores[0])
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
        .unwrap();

    let output = repo
        .wt_command()
        .args(["list", "--format=json"])
        .env("TMPDIR", &tmp)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !stores[0].exists(),
        "the second list must remove the abandoned object database"
    );
    assert_eq!(
        std::fs::read_to_string(&runs).unwrap(),
        "run\n",
        "the second list must not run the merge driver"
    );
    let list: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let feature = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["branch"] == "feature")
        .unwrap();
    assert_eq!(feature["display"]["state"], "diverged");
    assert_eq!(
        feature["default_branch"]["diff"],
        serde_json::json!({"added": 1, "deleted": 0})
    );
    assert_eq!(feature["default_branch"]["merge_conflicts"], false);
}
