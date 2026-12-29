use crate::common::{
    BareRepoTest, SLEEP_FOR_ABSENCE_CHECK, TestRepo, TestRepoBase, add_force_duplicate,
    configure_directive_file, directive_file, make_snapshot_cmd, repo, repo_with_remote,
    setup_snapshot_settings, setup_temp_snapshot_settings,
};
#[cfg(unix)]
use crate::common::{temp_home, wt_bin};
use ansi_str::AnsiStr;
use insta::assert_snapshot;
use insta_cmd::assert_cmd_snapshot;
use path_slash::PathExt as _;
use rstest::rstest;
use std::fs;
use std::path::{Path, PathBuf};

#[rstest]
fn test_remove_from_worktree(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-wt");
    repo.run_git(&["config", "branch.feature-wt.remote", "origin"]);
    repo.run_git(&["config", "branch.feature-wt.merge", "refs/heads/feature-wt"]);

    // Run remove from within the worktree
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &[],
        Some(&worktree_path)
    ));

    // The deleted branch takes its config with it, as with `git branch -D`.
    let config = repo.git_output(&["config", "--local", "--list", "--name-only"]);
    assert!(!config.contains("branch.feature-wt."), "{config}");
}

/// Removing the current worktree warns about the directory change even when
/// the primary worktree it falls back to is on a detached HEAD, and the
/// explicit-path hint addresses that worktree by path, not by its label.
#[rstest]
fn test_remove_from_worktree_detached_primary(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-wt");
    repo.run_git(&["checkout", "--detach"]);
    // Installed integration plus the test binary's path-qualified argv[0]
    // selects the explicit-path hint.
    repo.configure_shell_integration();

    let output = make_snapshot_cmd(&repo, "remove", &[], Some(&worktree_path))
        .env("SHELL", "/bin/zsh")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("Worktree for detached worktree @")
            && stderr.contains("but cannot change directory"),
        "{stderr}"
    );
    // Windows invokes `wt.exe`, which gets its own, more targeted hint.
    if cfg!(not(windows)) {
        assert!(
            stderr.contains("To change directory, run wt switch ")
                && !stderr.contains("switch detached worktree"),
            "{stderr}"
        );
    }
}

/// Merge and remove must advise activating the current shell's installed
/// integration, not reinstalling it or restarting a different login shell.
#[cfg(unix)]
#[rstest]
#[case("remove", "zsh", "remove_installed_shell_inactive")]
#[case("merge", "zsh", "merge_installed_shell_inactive")]
#[case("remove", "fish", "remove_current_shell_not_installed")]
#[case("merge", "fish", "merge_current_shell_not_installed")]
fn test_removal_shell_activation_advice(
    mut repo: TestRepo,
    #[case] command: &str,
    #[case] current_shell: &str,
    #[case] snapshot: &str,
) {
    use std::os::unix::process::CommandExt;

    repo.configure_shell_integration(); // Installs zsh integration only.
    let worktree_path = repo.add_worktree("feature");
    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let args = if command == "remove" {
            ["--foreground", "--yes"]
        } else {
            ["--yes", "--no-squash"]
        };
        let mut cmd = make_snapshot_cmd(&repo, command, &args, Some(&worktree_path));
        cmd.arg0("wt"); // Invoke through PATH, without the wrapper's cd directive.
        cmd.env("SHELL", "/bin/zsh");
        cmd.env("WORKTRUNK_TEST_PARENT_SHELL", current_shell);
        assert_cmd_snapshot!(snapshot, cmd);
    });
}

/// Installation advice must use the installer's wrapper-aware state: a
/// legacy fish wrapper needs migration, while current fish/Nushell wrappers
/// need activation. Exercise the real installer and removal output together.
#[cfg(unix)]
#[rstest]
#[case("fish", true, "remove", "remove_legacy_fish_needs_install")]
#[case("fish", false, "remove", "remove_current_fish_needs_activation")]
#[case("nu", false, "remove", "remove_current_nushell_needs_activation")]
#[case("fish", false, "switch", "switch_current_fish_needs_activation")]
fn test_removal_wrapper_installation_advice(
    mut repo: TestRepo,
    temp_home: tempfile::TempDir,
    #[case] shell: &str,
    #[case] legacy: bool,
    #[case] command: &str,
    #[case] snapshot: &str,
) {
    use crate::common::{set_temp_home_env, setup_snapshot_settings_with_home};
    use std::os::unix::process::CommandExt;

    let home = crate::common::canonical_temp_home(&temp_home);
    let autoload = home.join(".local/share/nushell/vendor/autoload");
    if legacy {
        let path = home.join(".config/fish/conf.d/wt.fish");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, worktrunk::shell::Shell::Fish.config_line("wt")).unwrap();
    } else {
        let mut install = repo.wt_command();
        set_temp_home_env(&mut install, &home);
        install.env("WORKTRUNK_TEST_NU_VENDOR_AUTOLOAD_DIR", &autoload);
        let output = install
            .args(["config", "shell", "install", shell, "--yes"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    // Completion availability must not determine whether the shell wrapper
    // is installed. A directory at the completion-file path is unreadable as
    // a file, while the installed fish wrapper remains valid.
    if shell == "fish" && !legacy {
        let completion = home.join(".config/fish/completions/wt.fish");
        fs::remove_file(&completion).unwrap();
        fs::create_dir(&completion).unwrap();
    }
    let worktree = repo.add_worktree("feature");
    let settings = setup_snapshot_settings_with_home(&repo, &temp_home);
    settings.bind(|| {
        let args: &[&str] = if command == "remove" {
            &["--foreground", "--yes"]
        } else {
            &["main"]
        };
        let mut cmd = make_snapshot_cmd(&repo, command, args, Some(&worktree));
        set_temp_home_env(&mut cmd, &home);
        cmd.env("WORKTRUNK_TEST_NU_VENDOR_AUTOLOAD_DIR", &autoload);
        cmd.env("WORKTRUNK_TEST_PARENT_SHELL", shell);
        cmd.arg0("wt");
        assert_cmd_snapshot!(snapshot, cmd);
    });
}

// `--reap` (experimental) with no processes running under the worktree: the
// reap phase reports it found nothing, then removal proceeds normally. A fresh
// worktree has no processes with a cwd under it, so this is deterministic
// (and identical whether or not `lsof` is installed on the runner).
#[cfg(unix)]
#[rstest]
fn test_remove_reap_no_processes(mut repo: TestRepo) {
    repo.add_worktree("feature-reap");

    // Remove by name from the primary worktree so the reap scans the removed
    // worktree's path, not the current one.
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--reap", "feature-reap"],
        None
    ));
}

// `--reap` (experimental) with a real process running under the worktree: the
// detached child is discovered and terminated before removal. Whether the
// controlling-terminal guard reaps it depends on the test's own terminal
// (none in CI → reaped; a TTY on a dev box → spared), so the assertion
// branches on that terminal — read directly from the session (`/dev/tty`),
// the property the child inherits at spawn, not probed via a second
// `lsof`/`ps` snapshot, which can transiently fail under suite load and
// predict the branch `wt`'s own probe then contradicts.
#[cfg(unix)]
#[rstest]
fn test_remove_reap_kills_process(mut repo: TestRepo) {
    use crate::common::{wait_for, wait_for_worktree_removed};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use worktrunk::git::reap;

    let worktree_path = repo.add_worktree("feature-reapkill");
    let canonical = std::fs::canonicalize(&worktree_path).unwrap();

    // A detached child whose cwd is the worktree — the shape `--reap` targets.
    let mut child = Command::new("sleep")
        .arg("60")
        .current_dir(&canonical)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = child.id();

    // Wait until the platform probe reports the child's cwd.
    wait_for(&format!("child {pid} in cwd discovery"), || {
        reap::processes_under(&canonical)
            .iter()
            .any(|p| p.pid == pid)
    });

    // The guard reaps the child iff it holds no controlling terminal — which
    // it inherited from this process's session, so read the session directly:
    // `/dev/tty` opens iff the session has a controlling terminal.
    let will_reap = std::fs::File::open("/dev/tty").is_err();

    // Linux discovery must not depend on lsof completing its system-wide
    // scan. An empty lsof result reproduces the timeout's lost output.
    #[cfg(target_os = "linux")]
    let mock_bin = {
        use crate::common::mock_commands::{MockConfig, MockResponse};
        let bin_dir = repo.root_path().join(".bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        MockConfig::new("lsof")
            .command("_default", MockResponse::output(""))
            .write(&bin_dir);
        bin_dir
    };

    let run_remove = |repo: &TestRepo| {
        let mut cmd = repo.wt_command();
        cmd.args(["remove", "--reap", "feature-reapkill"]);
        #[cfg(target_os = "linux")]
        {
            crate::common::prepend_path(&mut cmd, &mock_bin);
            cmd.env("WORKTRUNK_TEST_MOCK_CONFIG_DIR", &mock_bin);
        }
        let output = cmd.output().unwrap();
        String::from_utf8_lossy(&output.stderr).into_owned()
    };

    if will_reap {
        // `sleep` is a child of *this* test process, so once `wt` signals it,
        // its parent (us) must `wait()` to reap the zombie — otherwise it
        // lingers and `wt`'s liveness check (`kill(pid, 0)`) still sees it.
        // Real reap targets aren't `wt`'s children, so they simply vanish. A
        // thread already blocked in `wait()` reaps it the instant it exits.
        let reaper = std::thread::spawn(move || child.wait().unwrap());
        let stderr = run_remove(&repo);
        if !stderr.contains("Reaping 1 process under") {
            // On a regression, release the test child promptly before failing.
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        let status = reaper.join().unwrap();

        assert!(
            stderr.contains("Reaping 1 process under") && stderr.contains("Reaped 1 process"),
            "expected reap output, got:\n{stderr}"
        );
        // Terminated by a signal (SIGTERM, or SIGKILL if it ignored SIGTERM).
        assert!(!status.success());
    } else {
        let stderr = run_remove(&repo);
        assert!(
            stderr.contains("No processes to reap"),
            "expected no-reap output, got:\n{stderr}"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    // The reap phase prints before the removal runs, so neither branch's
    // output proves the removal itself completed.
    wait_for_worktree_removed(&worktree_path);
}

// `--reap` (experimental) with a process *holding* a controlling terminal
// under the worktree: the guard spares it. Unlike
// `test_remove_reap_kills_process` this doesn't branch on the suite's own
// terminal — the child gets a fresh PTY as its controlling terminal at spawn
// (portable_pty runs it as a session leader on the slave side), so the spared
// branch runs deterministically in every environment, CI included.
//
// From the outside a spared process is indistinguishable from an undiscovered
// one (both print "No processes to reap"), so the test first proves discovery
// sees the child, then pins the guard's verdict in-process. The load-bearing
// assertion is the child surviving removal — the data-safety contract — which
// a guard regression fails whenever discovery succeeds.
#[cfg(unix)]
#[rstest]
fn test_remove_reap_spares_terminal_process(mut repo: TestRepo) {
    use crate::common::{open_pty_with_size, wait_for, wait_for_worktree_removed};
    use portable_pty::CommandBuilder;
    use worktrunk::git::reap;

    let worktree_path = repo.add_worktree("feature-reapspare");
    let canonical = std::fs::canonicalize(&worktree_path).unwrap();

    // The "keep-me" shape: a terminal-holding process cwd'd in the worktree.
    // `sleep` writes nothing, so the never-read master can't fill and block it;
    // 600s bounds the leak if an assertion panics before cleanup.
    let pty = open_pty_with_size(24, 80);
    let mut cmd = CommandBuilder::new("sleep");
    cmd.arg("600");
    cmd.cwd(&canonical);
    let mut child = pty.slave.spawn_command(cmd).unwrap();
    let pid = child.process_id().unwrap();

    // Same presence poll as the kill test: prove discovery sees the child
    // before asking what the guard makes of it.
    wait_for(
        &format!("child {pid} in cwd discovery — is lsof installed and able to read process cwds?"),
        || {
            reap::processes_under(&canonical)
                .iter()
                .any(|p| p.pid == pid)
        },
    );

    // The guard's verdict, pinned in-process: discovered but not reapable.
    // (A transiently failed `ps` probe also yields "not reapable" — the
    // fail-safe points the same way as the contract, so this can't flake.)
    assert!(
        !reap::collect_reapable(&canonical)
            .iter()
            .any(|p| p.pid == pid),
        "terminal-holding child {pid} was classified reapable"
    );

    let output = repo
        .wt_command()
        .args(["remove", "--reap", "feature-reapspare"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("No processes to reap"),
        "expected no-reap output, got:\n{stderr}"
    );
    // The reap phase prints before the removal runs, so confirm the removal
    // actually happened — otherwise the survival assertion below would hold
    // just as well for a `wt` that gave up before touching the worktree.
    assert!(output.status.success(), "remove failed; stderr:\n{stderr}");
    wait_for_worktree_removed(&worktree_path);
    assert!(
        child.try_wait().unwrap().is_none(),
        "spared child {pid} was killed during removal"
    );

    let _ = child.kill();
    let _ = child.wait();
}

/// Background removal hands its cleanup to a detached process, which must
/// spawn without temporary storage when the system temporary directory is
/// unusable.
#[cfg(unix)]
#[rstest]
fn test_remove_background_with_unavailable_system_temp_directory(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature");
    let missing_temp = repo.root_path().join("missing-temp");
    assert!(!missing_temp.exists());

    let output = repo
        .wt_command()
        .args(["remove", "feature", "--yes"])
        .env("TMPDIR", &missing_temp)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && !stderr.contains("Failed"),
        "remove should succeed with an unavailable TMPDIR; stderr:\n{stderr}"
    );
    assert!(!worktree_path.exists());
}

#[rstest]
fn test_remove_internal_mode(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-internal");

    // Directive file guards must live through command execution
    let (cd_path, _guard) = directive_file();
    assert_cmd_snapshot!({
        let mut cmd = make_snapshot_cmd(&repo, "remove", &[], Some(&worktree_path));
        configure_directive_file(&mut cmd, &cd_path);
        cmd
    });
}

///
/// When git runs a subcommand, it sets `GIT_EXEC_PATH` in the environment.
/// Shell integration cannot work in this case because cd directives cannot
/// propagate through git's subprocess to the parent shell.
#[rstest]
fn test_remove_as_git_subcommand(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-git-subcmd");

    // Remove with GIT_EXEC_PATH set (simulating `git wt remove ...`)
    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "remove", &[], Some(&worktree_path));
        crate::common::configure_git_subcommand(&mut cmd, &repo);
        assert_cmd_snapshot!("remove_as_git_subcommand", cmd);
    });
}

#[rstest]
fn test_remove_locked_worktree(mut repo: TestRepo) {
    // Create a worktree and lock it
    let _worktree_path = repo.add_worktree("locked-feature");
    repo.lock_worktree("locked-feature", Some("Testing lock"));

    // Try to remove the locked worktree - should fail with helpful error
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["locked-feature"],
        None
    ));
}

#[rstest]
fn test_remove_locked_worktree_no_reason(mut repo: TestRepo) {
    // Create a worktree and lock it without a reason
    let _worktree_path = repo.add_worktree("locked-no-reason");
    repo.lock_worktree("locked-no-reason", None);

    // Try to remove - should show error without parenthesized reason
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["locked-no-reason"],
        None
    ));
}

#[rstest]
fn test_remove_locked_current_worktree(mut repo: TestRepo) {
    // Create a worktree, switch to it, and lock it
    let worktree_path = repo.add_worktree("locked-current");
    repo.lock_worktree("locked-current", Some("Do not remove"));

    // Try to remove current (locked) worktree - should fail
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &[],
        Some(&worktree_path)
    ));
}

#[rstest]
fn test_remove_locked_detached_worktree(mut repo: TestRepo) {
    // Create a worktree, detach HEAD, and lock it
    let worktree_path = repo.add_worktree("locked-detached");
    repo.detach_head_in_worktree("locked-detached");
    repo.lock_worktree("locked-detached", Some("Detached and locked"));

    // Try to remove from within the locked detached worktree - should fail
    // This exercises exact-path removal of the current locked worktree.
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &[],
        Some(&worktree_path)
    ));
}

#[rstest]
fn test_remove_locked_detached_multi(mut repo: TestRepo) {
    // Test multi-remove where current worktree (@ target) is locked and detached
    let _other_worktree = repo.add_worktree("other");
    let _locked_worktree = repo.add_worktree("locked-detached");
    repo.detach_head_in_worktree("locked-detached");
    repo.lock_worktree("locked-detached", Some("Locked detached"));

    // From the locked detached worktree, try to remove @ and other
    // The @ resolves to current (locked-detached) which is locked
    let locked_path = repo.worktree_path("locked-detached");
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["@", "other"],
        Some(locked_path)
    ));
}

/// Regression test for #3645: a locked worktree whose directory is currently
/// absent must still honor the lock on removal. The missing-directory fallback
/// used to run before the lock guard, so `wt remove` pruned the registration
/// and fell through to branch deletion — bypassing the lock entirely. A lock
/// says "don't remove this", and a temporarily-unreachable directory (removable
/// media, a network mount, a dropped VPN) is exactly the case it exists for.
#[rstest]
fn test_remove_locked_worktree_directory_missing(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("locked-missing");
    repo.lock_worktree("locked-missing", Some("Detachable media"));

    // Simulate the directory becoming unreachable (unmounted media, etc.).
    std::fs::remove_dir_all(&worktree_path).expect("Failed to remove worktree directory");

    // `wt remove` must refuse: the lock guards the branch and registration even
    // though the directory is currently absent.
    let output = repo
        .wt_command()
        .args(["remove", "locked-missing"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "wt remove should fail on a locked worktree even when its directory is missing.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    // The branch must survive.
    let branch_exists = repo
        .git_command()
        .args(["branch", "--list", "locked-missing"])
        .run()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&branch_exists.stdout)
            .trim()
            .is_empty(),
        "Branch should NOT be deleted for a locked worktree",
    );

    // The (stale) registration must NOT be pruned — the lock still guards it.
    let list_after = repo
        .git_command()
        .args(["worktree", "list", "--porcelain"])
        .run()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&list_after.stdout).contains("locked-missing"),
        "Locked worktree registration should NOT be pruned",
    );
}

/// Regression test for #3769. Detaching a worktree's HEAD severs the only link
/// git records between it and the branch, so the branch really has no worktree
/// and deleting the ref alone is the right operation — the directory is left on
/// disk either way, and `wt remove <path>` is what clears it.
///
/// What was wrong was the report: `○ No worktree found for branch <name>` reads
/// as "nothing is there" while a directory sits at exactly that path. The
/// removal must still happen, and must now name what it left behind.
#[rstest]
fn test_remove_branch_whose_worktree_was_detached(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("detached-later");
    repo.detach_head_in_worktree("detached-later");

    let output = repo
        .wt_command()
        .args(["remove", "detached-later", "--foreground", "--yes"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "the branch has no worktree, so removing it is the right operation.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    // The branch goes, because nothing is checked out on it.
    let branch_exists = repo
        .git_command()
        .args(["branch", "--list", "detached-later"])
        .run()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&branch_exists.stdout)
            .trim()
            .is_empty(),
        "Branch should be deleted — no worktree holds it",
    );

    // The detached worktree is untouched, and the output says so rather than
    // leaving the user to discover it.
    assert!(
        worktree_path.exists(),
        "Detached worktree must be left alone"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("a detached worktree is @"),
        "Output must name the directory it left behind; stderr:\n{stderr}"
    );
}

/// The wording: the info line names the detached worktree alongside the branch
/// it no longer belongs to, and the hint gives the path spelling that removes
/// it.
#[rstest]
fn test_remove_branch_with_detached_worktree_message(mut repo: TestRepo) {
    repo.add_worktree("feature-detached-strand");
    repo.detach_head_in_worktree("feature-detached-strand");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-detached-strand"],
        None
    ));
}

/// The default branch's expected path is the main worktree, so a detached main
/// worktree would match — but `wt remove <that path>` refuses the main worktree,
/// so naming it would be a dead end. The default-branch refusal, which is the
/// accurate answer, is what surfaces.
#[rstest]
fn test_remove_default_branch_with_detached_main_worktree(repo: TestRepo) {
    repo.run_git(&["checkout", "--detach", "HEAD"]);

    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "remove", &["main"], None));
}

/// `-D` is what reaches the annotation for the default branch: without it
/// `check_not_default_branch` errors first, so the case above never exercises
/// the exclusion it appears to be about. `compute_worktree_path` returns the
/// repo root for the default branch of a non-bare repo, and a detached main
/// worktree passes every other predicate in the `find` — `is_linked()` is the
/// only thing keeping the removal from pointing at a directory `wt remove`
/// refuses outright.
#[rstest]
fn test_remove_default_branch_force_with_detached_main_worktree(repo: TestRepo) {
    repo.run_git(&["checkout", "--detach", "HEAD"]);

    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "remove", &["-D", "main"], None));
}

/// A detached worktree at the templated path must not make a name that is no
/// longer a branch look like one: once the ref is gone, the missing branch is
/// what gets reported.
#[rstest]
fn test_remove_missing_branch_with_detached_worktree_at_its_path(mut repo: TestRepo) {
    repo.add_worktree("feature-detached-orphan");
    repo.detach_head_in_worktree("feature-detached-orphan");
    repo.run_git(&["branch", "-D", "feature-detached-orphan"]);

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-detached-orphan"],
        None
    ));
}

/// `--no-delete-branch` deletes nothing, so the removal is a no-op — but the
/// detached worktree is still worth naming, since "no worktree found" misreads
/// the same way whether or not a ref goes with it.
#[rstest]
fn test_remove_branch_with_detached_worktree_keeping_branch(mut repo: TestRepo) {
    repo.add_worktree("feature-detached-keep");
    repo.detach_head_in_worktree("feature-detached-keep");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--no-delete-branch", "feature-detached-keep"],
        None
    ));
}

/// An unintegrated branch keeps its ref under `SafeDelete`, and the detached
/// worktree at its path is named all the same — the note is about the directory
/// on disk, not about what happened to the ref.
#[rstest]
fn test_remove_unmerged_branch_with_detached_worktree_reports_it(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-detached-unmerged");
    std::fs::write(worktree_path.join("feature.txt"), "new feature").unwrap();
    repo.git_command()
        .args(["add", "feature.txt"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add feature"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();
    repo.detach_head_in_worktree("feature-detached-unmerged");

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-detached-unmerged"],
        None
    ));
}

/// A detached worktree whose directory is already gone is stale metadata for
/// `wt step prune` to sweep — there is nothing on disk to point the user at, so
/// the removal says nothing extra.
#[rstest]
fn test_remove_branch_with_prunable_detached_worktree(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-detached-gone");
    repo.detach_head_in_worktree("feature-detached-gone");
    std::fs::remove_dir_all(&worktree_path).unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["-D", "feature-detached-gone"],
        None
    ));
}

/// Pruning a stale checkout must not hide a separate detached worktree left at
/// the branch's configured path.
#[rstest]
fn test_remove_branch_with_stale_and_detached_worktrees(mut repo: TestRepo) {
    let detached_path = repo.add_worktree("detached-and-pruned");
    repo.detach_head_in_worktree("detached-and-pruned");

    let stale_path = repo.path().parent().unwrap().join("stale-branch-checkout");
    repo.run_git(&[
        "worktree",
        "add",
        stale_path.to_str().unwrap(),
        "detached-and-pruned",
    ]);
    std::fs::remove_dir_all(stale_path).unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["detached-and-pruned"],
        None
    ));
    assert!(detached_path.is_dir());
}

#[rstest]
fn test_remove_by_name_from_main(mut repo: TestRepo) {
    // Create a worktree
    let _worktree_path = repo.add_worktree("feature-a");

    // Remove it by name from main repo
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "remove", &["feature-a"], None));
}

#[rstest]
fn test_remove_by_name_from_other_worktree(mut repo: TestRepo) {
    // Create two worktrees
    let worktree_a = repo.add_worktree("feature-a");
    let _worktree_b = repo.add_worktree("feature-b");

    // From worktree A, remove worktree B by name
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-b"],
        Some(&worktree_a)
    ));
}

#[rstest]
fn test_remove_current_by_name(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-current");

    // Remove current worktree by specifying its name
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-current"],
        Some(&worktree_path)
    ));
}

///
/// Regression test for bug where `wt remove npm` would show "Cannot create worktree for npm"
/// when the expected path was occupied. Resolution skips the path occupation check entirely,
/// correctly treating this as a branch-only removal.
///
/// Setup:
/// - Branch `npm` exists but has no worktree
/// - The expected path for `npm` (repo.npm) is occupied by a different branch's worktree
///
/// Expected behavior:
/// - Warning: "No worktree found for branch npm"
/// - Success: Branch deleted (same commit as main)
#[rstest]
fn test_remove_branch_no_worktree_path_occupied(mut repo: TestRepo) {
    // Create branch `npm` without a worktree
    repo.git_command().args(["branch", "npm"]).run().unwrap();

    // Create a worktree for a different branch at the path where `npm` worktree would be
    // (the path template puts worktrees at ../repo.branch, so ../repo.npm would be npm's path)
    let _other_worktree = repo.add_worktree("other");

    // Manually move the worktree to occupy npm's expected path
    // First, get the expected path for npm
    let npm_expected_path = repo.root_path().parent().unwrap().join(format!(
        "{}.npm",
        repo.root_path().file_name().unwrap().to_str().unwrap()
    ));
    let other_path = repo.root_path().parent().unwrap().join(format!(
        "{}.other",
        repo.root_path().file_name().unwrap().to_str().unwrap()
    ));

    // Remove the worktree metadata and move the directory
    repo.git_command()
        .args([
            "worktree",
            "remove",
            "--force",
            other_path.to_str().unwrap(),
        ])
        .run()
        .unwrap();

    // Create worktree at npm's expected path but for the "other" branch
    repo.git_command()
        .args([
            "worktree",
            "add",
            npm_expected_path.to_str().unwrap(),
            "other",
        ])
        .run()
        .unwrap();

    // Now: branch `npm` exists, no worktree for it, but npm's expected path has `other` branch
    // Running `wt remove npm` should show "No worktree found" NOT "Cannot create worktree"
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "remove", &["npm"], None));
}

#[rstest]
fn test_remove_multiple_nonexistent_force(repo: TestRepo) {
    // Try to force-remove multiple branches that don't exist
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["-D", "foo", "bar", "baz"],
        None
    ));
}

#[rstest]
fn test_remove_remote_only_branch(#[from(repo_with_remote)] repo: TestRepo) {
    // Create a remote-only branch by pushing a branch then deleting it locally
    repo.run_git(&["branch", "remote-feature"]);
    repo.run_git(&["push", "origin", "remote-feature"]);
    repo.run_git(&["branch", "-D", "remote-feature"]);
    repo.run_git(&["fetch", "origin"]);

    // Try to remove a branch that only exists on remote - should get helpful error
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["remote-feature"],
        None
    ));
}

#[rstest]
fn test_remove_nonexistent_branch(repo: TestRepo) {
    // Try to remove a branch that doesn't exist at all
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "remove", &["nonexistent"], None));
}

/// A directory holding no worktree — a skeleton left behind by an interrupted
/// create — is reported as the directory it is. Resolution falls through to a
/// branch name, and reporting that would send the user to a branch listing the
/// path could never appear in.
///
/// Spelled `../<sibling>`, which is both worktrunk's own layout and the shape
/// that resolves against the cwd rather than against `-C`; the absolute form is
/// covered at the unit boundary.
#[rstest]
fn test_remove_path_holding_no_worktree(repo: TestRepo) {
    let leftover = repo.root_path().parent().unwrap().join("repo.leftover");
    std::fs::create_dir_all(&leftover).unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["../repo.leftover"],
        None
    ));
}

/// A worktree directory deleted and *recreated* is a stale registration like
/// one deleted outright, and is cleaned up the same way: the entry is
/// unregistered and the branch removed, while the directory itself stays.
/// `git worktree remove` refuses this entry, `--force` included, so handing
/// it to git would surface as a raw `exit 128`.
/// `test_remove_pruned_worktree_directory_missing` covers the absent half.
#[rstest]
fn test_remove_worktree_directory_recreated(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature");
    std::fs::remove_dir_all(&worktree_path).unwrap();
    std::fs::create_dir_all(&worktree_path).unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "remove", &["feature"], None));
    assert!(
        worktree_path.is_dir(),
        "the recreated directory should stay"
    );
}

/// A stale worktree whose registration holds staged changes is refused, with
/// the repair that restores it; `--force` discards them as it discards a live
/// worktree's uncommitted changes.
#[rstest]
fn test_remove_stale_worktree_holding_staged_changes(mut repo: TestRepo) {
    let wt_path = repo.add_worktree("feature");
    std::fs::write(wt_path.join("new.txt"), "work").unwrap();
    repo.run_git_in(&wt_path, &["add", "new.txt"]);
    std::fs::remove_file(wt_path.join(".git")).unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "remove", &["feature"], None));

    let output = repo
        .wt_command()
        .args(["remove", "-f", "feature", "--yes"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let list = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(!list.contains("prunable"), "worktrees:\n{list}");
    assert!(
        wt_path.join("new.txt").is_file(),
        "the directory's files stay"
    );
}

/// An orphan worktree's branch is unborn, so there is no local branch to
/// delete or retain, even with a remote branch of that name: removing the
/// worktree, or pruning a stale one, is the whole removal.
#[rstest]
fn test_remove_orphan_worktree(#[from(repo_with_remote)] repo: TestRepo) {
    let remove = |branch: &str| {
        repo.run_git(&[
            "update-ref",
            &format!("refs/remotes/origin/{branch}"),
            "HEAD",
        ]);
        let wt_path = repo
            .root_path()
            .parent()
            .unwrap()
            .join(format!("repo.{branch}"));
        repo.run_git(&[
            "worktree",
            "add",
            "--orphan",
            "-b",
            branch,
            wt_path.to_str().unwrap(),
        ]);
        if branch == "stale" {
            std::fs::remove_dir_all(&wt_path).unwrap();
        }
        let output = repo
            .wt_command()
            .args(["remove", branch, "--yes", "--foreground"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stderr)
            .ansi_strip()
            .to_string()
    };

    assert_snapshot!(remove("live"), @"
    ◎ Removing live worktree...
    ✓ Removed live worktree (1 file · [BYTES] B)
    ");
    assert_snapshot!(remove("stale"), @"✓ Pruned stale worktree for stale");
    let list = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(
        !list.contains("repo.live") && !list.contains("repo.stale"),
        "worktrees:\n{list}"
    );
}

/// A detached stale entry has no branch for the removal to fall back to, so
/// `wt remove` reports it rather than removing it; `wt step prune` is what
/// unregisters one.
#[rstest]
fn test_remove_stale_detached_worktree_reports_it(repo: TestRepo) {
    let wt_path = repo
        .root_path()
        .parent()
        .unwrap()
        .join("repo.detached-stale");
    repo.run_git(&[
        "worktree",
        "add",
        "--detach",
        wt_path.to_str().unwrap(),
        "HEAD",
    ]);
    std::fs::remove_dir_all(&wt_path).unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["../repo.detached-stale"],
        None
    ));
}

/// A registration whose directory now holds a *different* repository is not
/// this repository's worktree, and removing it would destroy that one — its
/// uncommitted work and, for a repo that was never pushed, the only copy of
/// its objects.
///
/// `--force` is the case that matters. It is the user waiving their own
/// uncommitted changes, never a claim about who owns the directory, and it is
/// where the dirty-worktree gate stops applying — so it must not carry the
/// removal through. `git worktree remove` refuses this same removal with
/// `--force`; worktrunk's fast path renames the directory itself instead of
/// asking git to, so it has to make the check for itself.
#[rstest]
fn test_remove_refuses_foreign_repository_at_worktree_path(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature");
    let parent = worktree_path.parent().unwrap().to_path_buf();
    let dir_name = worktree_path.file_name().unwrap().to_str().unwrap();

    // Replace the worktree with an unrelated repository at the same path — the
    // registration still resolves, and the occupant's own `.git` keeps git
    // from calling it prunable.
    std::fs::remove_dir_all(&worktree_path).unwrap();
    repo.run_git_in(&parent, &["init", "-b", "main", dir_name]);
    std::fs::write(worktree_path.join("precious.txt"), "unpushed work").unwrap();

    let output = repo
        .wt_command()
        .args(["remove", "--force", "feature", "--yes"])
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "wt remove --force must refuse a foreign repository at a registered path.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    // The refusal is worth nothing if the directory went anyway: removal
    // stages by rename and deletes in a detached process, so the exit code
    // alone would not catch a staged-then-deleted tree.
    assert!(
        worktree_path.join("precious.txt").exists(),
        "the foreign repository's uncommitted file must survive",
    );
    assert!(
        worktree_path.join(".git").is_dir(),
        "the foreign repository's object store must survive",
    );
}

/// The registration a worktree's `.git` file names — `<common>/worktrees/<id>`.
///
/// Read from the worktree rather than assembled from its directory name, so a
/// test never depends on how git derives the id.
fn registration_dir(worktree: &Path) -> PathBuf {
    let dot_git = std::fs::read_to_string(worktree.join(".git")).unwrap();
    let path = PathBuf::from(dot_git.trim().strip_prefix("gitdir: ").unwrap());
    if path.is_relative() {
        worktree.join(path)
    } else {
        path
    }
}

/// A registration whose directory now holds a *sibling worktree of the same
/// repository* is refused on the same terms, `--force` included.
///
/// This is the case repository-level ownership cannot see: the occupant's git
/// dir sits under `<common>/worktrees/` like any worktree of this repo, so only
/// the pointer back — the registration's `gitdir` file naming this directory —
/// tells the two registrations apart. git refuses it (`does not point back to
/// '.git/worktrees/<id>'`), and what removal would destroy is a live checkout
/// with its own uncommitted work.
///
/// The occupant has to be *moved* onto the path rather than created there:
/// `git worktree add` refuses a registered path, which is what leaves a plain
/// `mv` as the way this state arises.
///
/// The hint is part of the assertion. Moving the occupant back to the path its
/// own registration records — which is what the hint names — leaves `git
/// worktree prune` with only the stale entry to clear; from anywhere else both
/// registrations are prunable, and clearing them both would leave this checkout
/// pointing at a registration that no longer exists.
#[rstest]
fn test_remove_refuses_sibling_worktree_at_worktree_path(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature");
    let sibling_path = repo.add_worktree("other");

    std::fs::remove_dir_all(&worktree_path).unwrap();
    std::fs::rename(&sibling_path, &worktree_path).unwrap();
    std::fs::write(worktree_path.join("precious.txt"), "unpushed work").unwrap();

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--force", "feature", "--yes"],
        None
    ));

    // The refusal is worth nothing if the directory went anyway: removal stages
    // by rename and deletes in a detached process, so the exit code alone would
    // not catch a staged-then-deleted tree.
    assert!(
        worktree_path.join("precious.txt").exists(),
        "the sibling worktree's uncommitted file must survive",
    );
    assert!(
        worktree_path.join(".git").is_file(),
        "the sibling worktree's link to its own registration must survive",
    );
}

/// The ownership gate is re-decided at the rename, not carried over from
/// planning.
///
/// Removal asks twice — once while planning, once with nothing between it and
/// the `mv` into trash — and the approval prompt and this `pre-remove` hook run
/// in between. So the hook repoints the worktree's `.git` at a sibling's
/// registration, exactly the state the planning gate had just cleared, and the
/// second gate has to catch it. Resolving through a per-process cache instead
/// would answer from the planning-time read and delete the directory.
#[rstest]
fn test_remove_rechecks_ownership_after_pre_remove_hook(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature");
    let sibling_registration = registration_dir(&repo.add_worktree("other"));

    // Hooks run under a POSIX shell on every platform (Git Bash on Windows), and
    // a TOML literal string carries the `"` the format needs verbatim.
    let hook = format!(
        r#"printf "gitdir: %s" {} > {}"#,
        sibling_registration.to_slash_lossy(),
        worktree_path.join(".git").to_slash_lossy(),
    );
    repo.write_project_config(&format!("pre-remove = '{hook}'"));
    repo.commit("Add pre-remove config");
    repo.write_test_config(r#"worktree-path = "../{{ repo }}.{{ branch }}""#);
    repo.write_test_approvals(&format!(
        r#"[projects."../origin"]
approved-commands = ['{hook}']
"#
    ));

    let output = repo
        .wt_command()
        .args(["remove", "--foreground", "feature"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !output.status.success(),
        "removal must refuse once the hook has repointed the worktree.\nstderr: {stderr}"
    );
    assert!(
        stderr.contains("does not hold the worktree registered there"),
        "the refusal must come from the ownership gate, not the dirty check.\nstderr: {stderr}"
    );
    assert!(
        worktree_path.join("file.txt").exists(),
        "the worktree the hook repointed must survive.\nstderr: {stderr}"
    );
}

/// A registration using Git's configured path format is recognized and the
/// worktree removes normally.
///
/// Git 2.48 and newer honor `worktree.useRelativePaths` and enable the
/// `extensions.relativeWorktrees` repository extension. Older supported Git
/// versions ignore the setting and keep writing absolute registrations. A
/// hand-written relative entry would be unusable on Git 2.43, so Git creates
/// the entry: this exercises the relative form where supported and the absolute
/// form on older versions.
#[rstest]
fn test_remove_worktree_with_git_generated_registration_paths(mut repo: TestRepo) {
    repo.run_git(&["config", "worktree.useRelativePaths", "true"]);
    let worktree_path = repo.add_worktree("feature");
    let registration = registration_dir(&worktree_path);
    let gitdir = std::fs::read_to_string(registration.join("gitdir")).unwrap();
    let relative_extension_enabled = repo
        .git_command()
        .args(["config", "--get", "extensions.relativeWorktrees"])
        .run()
        .unwrap()
        .status
        .success();
    assert_eq!(
        Path::new(gitdir.trim()).is_relative(),
        relative_extension_enabled,
        "Git must write a relative registration exactly when it enables the repository extension",
    );

    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--foreground", "feature"],
        None
    ));
    assert!(
        !worktree_path.exists(),
        "the worktree directory must be gone",
    );
}

#[rstest]
fn test_remove_partial_success(mut repo: TestRepo) {
    // Create one valid worktree
    let feature_path = repo.add_worktree("feature");

    // `-` fails to resolve, as no previous branch is recorded, and `nonexistent`
    // resolves to a missing branch. Each is reported, and the valid worktree is
    // still removed.
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["-", "feature", "nonexistent"],
        None
    ));

    // Verify the valid worktree was actually removed
    assert!(
        !feature_path.exists(),
        "feature worktree should have been removed despite partial failure"
    );
}

/// Execution failures belong to their target, just like validation failures.
/// Successful JSON entries must still name the right targets after failures,
/// including branch-only removal and the current worktree executed last.
#[rstest]
#[case::hook_foreground("exit 7", true, "hook_foreground")]
#[case::hook_background("exit 7", false, "hook_background")]
#[case::dirty_foreground("printf uncommitted > dirty.txt", true, "dirty_foreground")]
#[case::dirty_background("printf uncommitted > dirty.txt", false, "dirty_background")]
fn test_remove_continues_after_execution_failures(
    mut repo: TestRepo,
    #[case] failure: &str,
    #[case] foreground: bool,
    #[case] snapshot_name: &str,
) {
    let hook = format!("case '{{{{ branch }}}}' in failed-*) {failure} ;; esac");
    repo.write_project_config(&format!("pre-remove = {hook:?}"));
    repo.commit("Add conditional pre-remove hook");
    let failed_a = repo.add_worktree("failed-a");
    let valid = repo.add_worktree("valid");
    let failed_b = repo.add_worktree("failed-b");
    let current = repo.add_worktree("current");
    repo.create_branch("branch-only");

    let mut cmd = repo.wt_command();
    // Select the logical current worktree without holding its directory open:
    // Windows cannot remove a live process's physical working directory.
    cmd.arg("-C").arg(&current).args([
        "remove",
        "current",
        "failed-a",
        "valid",
        "failed-b",
        "branch-only",
        "--format=json",
        "--yes",
    ]);
    if foreground {
        cmd.arg("--foreground");
    }
    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Failed hooks exit 4 and uncommitted changes exit 2, whichever target hits them.
    let status = if failure.starts_with("exit") { 4 } else { 2 };
    assert_eq!(output.status.code(), Some(status), "stderr:\n{stderr}");
    assert!(
        failed_a.exists() && failed_b.exists(),
        "failed targets must survive"
    );
    assert!(
        !valid.exists(),
        "a later valid worktree must be removed; stderr:\n{stderr}"
    );
    crate::common::wait_for_worktree_removed(&current);
    assert_branch_exists(&repo, "branch-only", false, &stderr);

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let branches: Vec<_> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["branch"].as_str().unwrap())
        .collect();
    assert_eq!(branches, ["valid", "branch-only", "current"]);
    setup_snapshot_settings(&repo).bind(|| {
        assert_snapshot!(format!("remove_continues_{snapshot_name}"), stderr);
    });
}

/// Cancellation retains completed removals in JSON and stops the batch before
/// its next worktree. The hook signals wt, as a supervisor would.
#[cfg(unix)]
#[rstest]
#[case::sigint("INT", 130)]
#[case::sigterm("TERM", 143)]
fn test_remove_interrupt_stops_batch(
    mut repo: TestRepo,
    #[case] signal: &str,
    #[case] exit_code: i32,
) {
    let hook = format!("if [ '{{{{ branch }}}}' = interrupted ]; then kill -{signal} $PPID; fi");
    repo.write_project_config(&format!("pre-remove = {hook:?}"));
    repo.commit("Add interrupting pre-remove hook");
    let completed = repo.add_worktree("completed");
    let interrupted = repo.add_worktree("interrupted");
    let later = repo.add_worktree("later");
    let output = repo
        .wt_command()
        .args([
            "remove",
            "completed",
            "interrupted",
            "later",
            "--foreground",
            "--yes",
            "--format=json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        crate::common::shell_exit_code(&output.status),
        Some(exit_code),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        interrupted.exists() && later.exists(),
        "interrupt must stop the current and later removals"
    );
    assert!(
        !completed.exists(),
        "the earlier removal must have completed"
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let items = json.as_array().unwrap();
    assert_eq!(items.len(), 1, "{json}");
    assert_eq!(items[0]["branch"], "completed");
    assert_eq!(items[0]["path"], completed.to_string_lossy().as_ref());
}

/// Ctrl-C stops the batch even when the hook catches it and exits with an
/// ordinary status, whether that is pre-commit's 130 or success: wt received
/// the key itself, so neither the current nor a later target is removed.
#[cfg(unix)]
#[rstest]
#[case::exit_130(130)]
#[case::exit_0(0)]
fn test_remove_ctrl_c_caught_by_hook_stops_batch(mut repo: TestRepo, #[case] hook_exit: i32) {
    let pid_file = repo.root_path().join("hook-pid");
    let hook = format!(
        "trap 'exit {hook_exit}' INT; echo $$ > {}; {}",
        shell_escape::unix::escape(pid_file.to_string_lossy()),
        crate::common::sigint_observable_wait("0.1"),
    );
    repo.write_project_config(&format!("pre-remove = {hook:?}"));
    repo.commit("Add pre-remove hook that catches Ctrl-C");
    let interrupted = repo.add_worktree("interrupted");
    let later = repo.add_worktree("later");
    let mut job = crate::common::SignalJob::spawn(
        &repo,
        &[
            "-vv",
            "remove",
            "interrupted",
            "later",
            "--foreground",
            "--yes",
        ],
        std::process::Stdio::null(),
    );
    job.interrupt_admitted_child(&repo, &pid_file);
    assert_eq!(crate::common::shell_exit_code(&job.wait()), Some(130));
    assert!(
        interrupted.exists() && later.exists(),
        "Ctrl-C must stop all removals"
    );
}

/// A Git child that a signal killed fails its target, like any Git failure:
/// the target is kept and later targets are still removed.
#[cfg(unix)]
#[rstest]
#[case::status("status", &[])]
#[case::force_over_commits("--count", &["--force"])]
#[case::detached_commit("--no-walk=unsorted", &[])]
#[case::force_over_detached_commit("--no-walk=unsorted", &["--force"])]
fn test_remove_killed_git_child_fails_its_target(
    mut repo: TestRepo,
    #[case] killed: &str,
    #[case] args: &[&str],
) {
    use std::os::unix::fs::PermissionsExt;

    let target = repo.add_worktree("target");
    if killed != "status" {
        repo.detach_head_in_worktree("target");
    }
    let later = repo.add_worktree("later");
    let bin_dir = repo.home_path().join("git-wrapper");
    fs::create_dir_all(&bin_dir).unwrap();
    let git = bin_dir.join("git");
    let real_git = which::which("git").unwrap();
    fs::write(
        &git,
        format!(
            r#"#!/bin/sh
case "$PWD $* " in {target}*" {killed} "*) kill -TERM $$ ;; esac
exec {real_git} "$@"
"#,
            target = shell_escape::unix::escape(target.to_string_lossy()),
            real_git = shell_escape::unix::escape(real_git.to_string_lossy()),
        ),
    )
    .unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cmd = repo.wt_command();
    crate::common::prepend_path(&mut cmd, &bin_dir);
    let output = cmd
        .args(["remove", "--foreground", "--yes"])
        .args(args)
        .args([target.as_path(), later.as_path()])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert_eq!(output.status.code(), Some(5), "{stderr}");
    assert!(stderr.contains("killed by signal 15"), "{stderr}");
    assert!(target.exists(), "{stderr}");
    assert_branch_exists(&repo, "target", true, &stderr);
    assert!(!later.exists(), "{stderr}");
}

#[rstest]
fn test_remove_by_name_dirty_target(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-dirty");

    // Create a dirty file in the target worktree
    std::fs::write(worktree_path.join("dirty.txt"), "uncommitted changes").unwrap();

    // Try to remove it by name from main repo
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "remove", &["feature-dirty"], None));
}

/// A user's status display preference must not weaken the destructive clean
/// gate. Both execution paths ultimately rename the worktree into trash, so a
/// false clean result would make the untracked file unrecoverable.
#[rstest]
#[case::foreground(&["--foreground"])]
#[case::background(&[])]
fn test_remove_refuses_untracked_files_hidden_by_user_config(
    mut repo: TestRepo,
    #[case] execution_args: &[&str],
) {
    let branch = "feature-hidden-untracked";
    let worktree_path = repo.add_worktree(branch);
    repo.run_git(&["config", "status.showUntrackedFiles", "no"]);
    fs::write(worktree_path.join("precious.txt"), "uncommitted work").unwrap();

    let hidden = repo
        .git_command()
        .args(["status", "--porcelain"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();
    assert!(
        hidden.stdout.is_empty(),
        "the fixture must demonstrate that the user setting hides the file"
    );
    let forced = repo
        .git_command()
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&forced.stdout).contains("?? precious.txt"),
        "the explicit safety query must reveal the untracked file"
    );

    let output = repo
        .wt_command()
        .arg("remove")
        .args(execution_args)
        .arg(branch)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !output.status.success(),
        "remove must refuse a worktree with hidden untracked files; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("has uncommitted changes") && stderr.contains("precious.txt"),
        "the dirty-worktree gate must explain the refusal; stderr:\n{stderr}"
    );
    assert!(
        worktree_path.join("precious.txt").exists(),
        "the hidden untracked file must remain recoverable"
    );
    assert_branch_exists(&repo, branch, true, &stderr);
}

/// An inherited `GIT_DIR` pinned to the invoking worktree makes
/// `ensure_clean` compare the target's working tree against the invoking
/// index. When those agree on a path, a genuinely dirty target reads as
/// clean and removal proceeds — a silent data-loss path (#4081).
#[rstest]
fn test_remove_refuses_dirty_target_when_git_dir_names_invoking_worktree(mut repo: TestRepo) {
    fs::write(repo.root_path().join("base.txt"), "base").unwrap();
    repo.run_git_in(repo.root_path(), &["add", "base.txt"]);
    repo.run_git_in(repo.root_path(), &["commit", "-m", "add base"]);

    let other_wt = repo.add_worktree("other");
    let feature_wt = repo.add_worktree("feature");

    fs::write(feature_wt.join("base.txt"), "modified").unwrap();
    repo.run_git_in(&feature_wt, &["add", "base.txt"]);
    repo.run_git_in(&feature_wt, &["commit", "-m", "feature edits base.txt"]);

    // Dirty against `other`'s HEAD, but matches `feature`'s index.
    fs::write(other_wt.join("base.txt"), "modified").unwrap();
    let status = repo
        .git_command()
        .args(["status", "--porcelain"])
        .current_dir(&other_wt)
        .run()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("base.txt"),
        "other must be genuinely dirty: {}",
        String::from_utf8_lossy(&status.stdout),
    );

    let git_dir = fs::read_to_string(feature_wt.join(".git")).unwrap();
    let git_dir = PathBuf::from(git_dir.trim().strip_prefix("gitdir: ").unwrap());

    let output = repo
        .wt_command()
        .current_dir(&feature_wt)
        .args(["remove", "other", "--yes"])
        .env("GIT_DIR", &git_dir)
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "wt remove must refuse when GIT_DIR names the invoking worktree.\nstdout: {}\nstderr: {stderr}",
        String::from_utf8_lossy(&output.stdout),
    );
    assert!(
        stderr.contains("has uncommitted changes"),
        "removal must be refused by the dirty gate, not another error: {stderr}"
    );
    assert!(other_wt.exists(), "the dirty target worktree must survive");
    assert_eq!(
        fs::read_to_string(other_wt.join("base.txt")).unwrap(),
        "modified",
        "uncommitted changes must survive",
    );
}

/// Stash advice includes untracked files, including alongside tracked edits.
#[rstest]
#[case::untracked_only(false)]
#[case::mixed(true)]
fn test_remove_stash_advice_preserves_untracked(mut repo: TestRepo, #[case] mixed: bool) {
    let worktree = repo.add_worktree("stash-advice");
    fs::write(worktree.join("draft.txt"), "untracked draft\n").unwrap();
    if mixed {
        fs::write(worktree.join("tracked.txt"), "original\n").unwrap();
        repo.run_git_in(&worktree, &["add", "tracked.txt"]);
        repo.run_git_in(&worktree, &["commit", "-m", "tracked file"]);
        fs::write(worktree.join("tracked.txt"), "modified\n").unwrap();
    }

    let output = repo
        .wt_command()
        .args(["remove", "stash-advice"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(!output.status.success());
    assert!(stderr.contains("git stash -u"), "{stderr}");
    repo.run_git_in(&worktree, &["stash", "-u"]);
    assert!(!worktree.join("draft.txt").exists());
    assert_eq!(
        repo.git_output(&["show", "stash^3:draft.txt"]),
        "untracked draft"
    );
    repo.run_git_in(&worktree, &["stash", "pop"]);
    assert_eq!(
        fs::read_to_string(worktree.join("draft.txt")).unwrap(),
        "untracked draft\n"
    );
    if mixed {
        assert_eq!(
            fs::read_to_string(worktree.join("tracked.txt")).unwrap(),
            "modified\n"
        );
    }
}

/// Force-discard disclosure observes changes made by an approved pre-remove
/// hook, and runs only after that hook succeeds.
#[rstest]
#[case::remove("printf data > hook-only.txt", true)]
#[case::abort("printf data > hook-only.txt; exit 1", false)]
fn test_force_discard_warning_after_pre_remove(
    mut repo: TestRepo,
    #[case] hook: &str,
    #[case] succeeds: bool,
) {
    repo.write_project_config(&format!("pre-remove = '{hook}'"));
    repo.commit("hook");
    let worktree = repo.add_worktree("force-hook");
    let output = repo
        .wt_command()
        .args(["remove", "force-hook", "--force", "--foreground", "--yes"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert_eq!(output.status.success(), succeeds, "{stderr}");
    if succeeds {
        assert!(
            stderr.contains("Discarding uncommitted changes (--force)"),
            "{stderr}"
        );
        assert!(stderr.contains("?? hook-only.txt"), "{stderr}");
        assert!(!worktree.exists());
    } else {
        assert!(
            !stderr.contains("Discarding uncommitted changes"),
            "{stderr}"
        );
        assert_eq!(
            fs::read_to_string(worktree.join("hook-only.txt")).unwrap(),
            "data"
        );
    }
}

/// --force allows removal of dirty worktrees (issue #658)
/// This test: untracked files, branch at same commit as main
#[rstest]
fn test_remove_force_with_untracked_files(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-untracked");

    // Create an untracked file (like devbox.lock, .env, build artifacts)
    std::fs::write(worktree_path.join("devbox.lock"), "untracked content").unwrap();

    // Verify git sees it as untracked only
    let status = repo
        .git_command()
        .args(["status", "--porcelain"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();
    let status_output = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_output.contains("?? devbox.lock"),
        "File should be untracked"
    );

    // Ignored files are not part of the backup
    std::fs::write(worktree_path.join(".gitignore"), "build.out\n").unwrap();
    std::fs::write(worktree_path.join("build.out"), "ignored content").unwrap();
    let head = repo.git_output(&["-C", worktree_path.to_str().unwrap(), "rev-parse", "HEAD"]);

    // Remove with --force should succeed
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--force", "feature-untracked"],
        None
    ));

    // The discarded changes survive the worktree and branch in the backup ref,
    // whose parent is the removed branch tip
    let backup = "refs/wt-backup/feature-untracked";
    assert_eq!(
        repo.git_output(&["show", &format!("{backup}:devbox.lock")]),
        "untracked content"
    );
    assert_eq!(repo.git_output(&["rev-parse", &format!("{backup}^")]), head);
    let tree = repo.git_output(&["ls-tree", "--name-only", backup]);
    assert!(
        !tree.contains("build.out"),
        "ignored file backed up: {tree}"
    );
}

/// A concurrent sweep must preserve the index of a suspended removal backup.
/// Git accepts a missing index as an empty tree, so losing it can otherwise
/// produce a successful, empty backup immediately before deleting user data.
#[cfg(unix)]
#[rstest]
fn test_remove_force_backup_survives_concurrent_index_sweep(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let worktree = repo.add_worktree("feature");
    fs::write(worktree.join("untracked.txt"), "recover this content\n").unwrap();
    let scratch = worktrunk::testing::test_tempdir();
    let bin_dir = scratch.path().join("bin");
    let temp_dir = scratch.path().join("temp");
    fs::create_dir(&bin_dir).unwrap();
    fs::create_dir(&temp_dir).unwrap();
    let swept = scratch.path().join("swept");
    let real_git = which::which("git").unwrap();
    let real_git = shell_escape::unix::escape(real_git.to_string_lossy());
    let shim = bin_dir.join("git");
    fs::write(
        &shim,
        format!(
            r#"#!/bin/sh
if [ "$1" = write-tree ] && [ -n "$GIT_INDEX_FILE" ] && [ -z "$WORKTRUNK_TEST_INDEX_SWEPT" ]; then
  touch -t 200001010000 "$GIT_INDEX_FILE" || exit 1
  index_dir=$(dirname "$GIT_INDEX_FILE")
  if [ -f "$index_dir/owner" ]; then
    touch -t 200001010000 "$index_dir" || exit 1
  fi
  env -u GIT_INDEX_FILE WORKTRUNK_TEST_INDEX_SWEPT=1 "$WORKTRUNK_TEST_WT" -C "$WORKTRUNK_TEST_REPO" step diff > /dev/null || exit 1
  touch "$WORKTRUNK_TEST_SWEPT" || exit 1
fi
exec {real_git} "$@"
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cmd = repo.wt_command();
    crate::common::prepend_path(&mut cmd, &bin_dir);
    let output = cmd
        .args([
            "remove",
            "feature",
            "--force",
            "--foreground",
            "--no-hooks",
            "--no-delete-branch",
            "--yes",
        ])
        .env("TMPDIR", &temp_dir)
        .env("WORKTRUNK_TEST_WT", crate::common::wt_bin())
        .env("WORKTRUNK_TEST_REPO", repo.root_path())
        .env("WORKTRUNK_TEST_SWEPT", &swept)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(swept.exists(), "concurrent sweep must have run");
    assert!(!worktree.exists(), "removal must complete");
    assert_eq!(
        repo.git_output(&["show", "refs/wt-backup/feature:untracked.txt"]),
        "recover this content"
    );
    assert_eq!(fs::read_dir(&temp_dir).unwrap().count(), 0);
}

/// A killed read of the worktree's `HEAD` is a failure, not an unborn branch:
/// read as one, `--force -D` backed up the changes without the branch tip and
/// then deleted the unmerged branch.
#[cfg(unix)]
#[rstest]
fn test_remove_force_keeps_branch_when_head_read_is_killed(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let worktree = repo.add_feature();
    fs::write(worktree.join("untracked.txt"), "recover this content\n").unwrap();
    let tip = repo.git_output(&["rev-parse", "refs/heads/feature"]);
    let scratch = worktrunk::testing::test_tempdir();
    let bin_dir = scratch.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    let real_git = which::which("git").unwrap();
    let real_git = shell_escape::unix::escape(real_git.to_string_lossy());
    let shim = bin_dir.join("git");
    fs::write(
        &shim,
        format!(
            r#"#!/bin/sh
if [ "$1" = rev-parse ] && [ "$2" = --verify ] && [ "$(pwd -P)" = "$WORKTRUNK_TEST_KILL_IN" ]; then
  for last; do :; done
  [ "$last" = HEAD ] && kill -KILL $$
fi
exec {real_git} "$@"
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cmd = repo.wt_command();
    crate::common::prepend_path(&mut cmd, &bin_dir);
    let output = cmd
        .args([
            "remove",
            "feature",
            "--force",
            "-D",
            "--foreground",
            "--no-hooks",
            "--yes",
        ])
        .env(
            "WORKTRUNK_TEST_KILL_IN",
            dunce::canonicalize(&worktree).unwrap(),
        )
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(5), "stderr:\n{stderr}");
    assert!(worktree.join("untracked.txt").exists(), "stderr:\n{stderr}");
    assert_eq!(repo.git_output(&["rev-parse", "refs/heads/feature"]), tip);
}

/// A `--force` backup that git can't take refuses the removal, before the
/// discard is announced. An untracked nested repo with no commits can't be
/// added to the snapshot.
#[rstest]
fn test_remove_force_refuses_when_backup_fails(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-unbackable");
    let nested = worktree_path.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    repo.git_command()
        .args(["init", "--quiet"])
        .current_dir(&nested)
        .run()
        .unwrap();

    let output = repo
        .wt_command()
        .args(["remove", "--force", "--foreground", "feature-unbackable"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(5), "{stderr}");
    assert!(
        stderr.contains("Failed to back up uncommitted changes; worktree not removed"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("Discarding uncommitted changes"),
        "{stderr}"
    );
    assert!(
        worktree_path.exists(),
        "worktree removed despite failed backup"
    );
}

/// Older backups can block both names a `--force` backup may take:
/// `feature` blocks `feature/login`, and `feature+login+/x` blocks the
/// `feature+login+` fallback. The removal is refused and nothing is lost.
#[rstest]
fn test_remove_force_refuses_when_both_backup_names_conflict(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature/login");
    std::fs::write(worktree_path.join("untracked.txt"), "precious").unwrap();
    let tip = repo.git_output(&["rev-parse", "refs/heads/feature/login"]);
    for older in ["feature", "feature+login+/x"] {
        repo.run_git(&["update-ref", &format!("refs/wt-backup/{older}"), "HEAD"]);
    }

    let output = repo
        .wt_command()
        .args(["remove", "--force", "--foreground", "feature/login"])
        .current_dir(repo.root_path())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(5), "{stderr}");
    for expected in [
        "Failed to back up uncommitted changes; worktree not removed",
        "Failed to create backup ref",
        // Git's refusal of the usual name, not of the fallback
        "refs/wt-backup/feature/login",
    ] {
        assert!(stderr.contains(expected), "missing {expected:?}: {stderr}");
    }
    assert!(!stderr.contains("feature+login+"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(worktree_path.join("untracked.txt")).unwrap(),
        "precious"
    );
    assert_eq!(
        repo.git_output(&["rev-parse", "refs/heads/feature/login"]),
        tip
    );
}

/// On a full disk, `git status` fails when it tries to save the refreshed
/// index, though it can read every change. `--force` must not take that for an
/// unreadable worktree and delete the changes without a backup.
#[cfg(unix)]
#[rstest]
fn test_remove_force_keeps_changes_when_disk_is_full(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-full-disk");
    let tracked = worktree_path.join("file.txt");
    std::fs::write(&tracked, "committed").unwrap();
    repo.run_git_in(&worktree_path, &["add", "."]);
    repo.run_git_in(&worktree_path, &["commit", "-m", "Add file"]);
    // Give a tracked file a new mtime with the same content so `git status`
    // has an index entry to refresh and tries to save the index.
    std::fs::File::options()
        .write(true)
        .open(&tracked)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    std::fs::write(worktree_path.join("untracked.txt"), "only copy").unwrap();

    // Run `wt` with every write failing, as on a full disk: with SIGXFSZ
    // ignored, a zero file-size limit returns an error instead of a signal.
    let mut cmd = std::process::Command::new("sh");
    repo.configure_wt_cmd(&mut cmd);
    let output = cmd
        .args(["-c", r#"trap '' XFSZ; ulimit -f 0; exec "$0" "$@""#])
        .arg(wt_bin())
        .current_dir(repo.root_path())
        .args(["remove", "--force", "--foreground", "feature-full-disk"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        worktree_path.join("untracked.txt").exists(),
        "changes deleted without a backup: {stderr}"
    );
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("Failed to back up uncommitted changes; worktree not removed"),
        "{stderr}"
    );
}

/// --force allows removal of dirty worktrees (issue #658)
/// This test: modified tracked file, branch ahead of main (unmerged)
#[rstest]
fn test_remove_force_with_modified_files(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-modified");

    // Add a file to the worktree and commit it first
    std::fs::write(worktree_path.join("tracked.txt"), "original content").unwrap();
    repo.git_command()
        .args(["add", "tracked.txt"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add tracked file"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();

    // Now modify the tracked file
    std::fs::write(worktree_path.join("tracked.txt"), "modified content").unwrap();

    // --force skips the clean-worktree check, so the removal proceeds
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--force", "feature-modified"],
        None
    ));
}

/// --force allows removal of dirty worktrees (issue #658)
/// This test: staged (uncommitted) file, branch at same commit as main
#[rstest]
fn test_remove_force_with_staged_files(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-staged");

    // Create and stage a new file (but don't commit)
    std::fs::write(worktree_path.join("staged.txt"), "staged content").unwrap();
    repo.git_command()
        .args(["add", "staged.txt"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();

    // --force skips the clean-worktree check, so the removal proceeds
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--force", "feature-staged"],
        None
    ));
}

/// --force + -D: dirty worktree AND unmerged branch
#[rstest]
fn test_remove_force_with_force_delete(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-dirty-unmerged");

    // Make a commit so the branch is ahead of main (unmerged)
    repo.git_command()
        .args(["commit", "--allow-empty", "-m", "feature commit"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();

    // Add untracked file to make the worktree dirty
    std::fs::write(worktree_path.join("untracked.txt"), "dirty").unwrap();

    // --force (dirty worktree) + -D (force delete unmerged branch)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--force", "-D", "feature-dirty-unmerged"],
        None
    ));
}

/// Regression test for issue #839: untracked files not deleted on Windows.
/// Verifies the worktree directory is actually removed, not just that the command succeeds.
#[rstest]
fn test_remove_force_actually_deletes_directory_with_untracked(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-untracked-delete");

    // Make a commit so the branch is ahead of main (unmerged)
    repo.git_command()
        .args(["commit", "--allow-empty", "-m", "feature commit"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();

    // Create untracked files (the scenario from issue #839)
    std::fs::write(worktree_path.join("untracked.txt"), "untracked content").unwrap();
    std::fs::create_dir_all(worktree_path.join("untracked_dir")).unwrap();
    std::fs::write(
        worktree_path.join("untracked_dir/nested.txt"),
        "nested untracked",
    )
    .unwrap();

    // Verify worktree exists before removal
    assert!(
        worktree_path.exists(),
        "Worktree should exist before removal"
    );

    // Remove with --force -D (the flags from issue #839)
    let output = repo
        .wt_command()
        .args([
            "remove",
            "--force",
            "-D",
            "--foreground",
            "feature-untracked-delete",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "wt remove --force -D should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The critical assertion: directory must actually be gone
    assert!(
        !worktree_path.exists(),
        "Worktree directory should be deleted after `wt remove --force -D`, but it still exists"
    );

    // Verify branch is also deleted
    let branch_list = repo
        .git_command()
        .args(["branch", "--list", "feature-untracked-delete"])
        .run()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&branch_list.stdout)
            .trim()
            .is_empty(),
        "Branch should be deleted with -D flag"
    );
}

#[rstest]
fn test_remove_multiple_worktrees(mut repo: TestRepo) {
    // Create three worktrees
    let _worktree_a = repo.add_worktree("feature-a");
    let _worktree_b = repo.add_worktree("feature-b");
    let _worktree_c = repo.add_worktree("feature-c");

    // Remove all three at once from main repo
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-a", "feature-b", "feature-c"],
        None
    ));
}

#[rstest]
fn test_remove_multiple_including_current(mut repo: TestRepo) {
    // Create three worktrees
    let worktree_a = repo.add_worktree("feature-a");
    let _worktree_b = repo.add_worktree("feature-b");
    let _worktree_c = repo.add_worktree("feature-c");

    // From worktree A, remove all three (including current)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-a", "feature-b", "feature-c"],
        Some(&worktree_a)
    ));
}

#[rstest]
fn test_remove_branch_not_fully_merged(mut repo: TestRepo) {
    // Create a worktree with an unmerged commit
    let worktree_path = repo.add_worktree("feature-unmerged");

    // Add a commit to the feature branch that's not in main
    std::fs::write(worktree_path.join("feature.txt"), "new feature").unwrap();
    repo.git_command()
        .args(["add", "feature.txt"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add feature"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();

    // Try to remove it from the main repo
    // Branch deletion should fail but worktree removal should succeed
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-unmerged"],
        None
    ));
}

#[rstest]
fn test_remove_foreground(mut repo: TestRepo) {
    // Create a worktree
    let _worktree_path = repo.add_worktree("feature-fg");

    // Remove it with --foreground flag from main repo
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--foreground", "feature-fg"],
        None
    ));
}

/// Tests that --force-delete and --no-delete-branch are mutually exclusive
#[rstest]
fn test_remove_conflicting_branch_flags(repo: TestRepo) {
    // Try to use both --force-delete (-D) and --no-delete-branch together
    // This should fail with an error
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["-D", "--no-delete-branch", "nonexistent"],
        None
    ));
}

#[rstest]
fn test_remove_foreground_unmerged(mut repo: TestRepo) {
    // Create a worktree with an unmerged commit
    let worktree_path = repo.add_worktree("feature-unmerged-fg");

    // Add a commit to the feature branch that's not in main
    std::fs::write(worktree_path.join("feature.txt"), "new feature").unwrap();
    repo.git_command()
        .args(["add", "feature.txt"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add feature"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();

    // Remove it with --foreground flag from main repo
    // Branch deletion should fail but worktree removal should succeed
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--foreground", "feature-unmerged-fg"],
        None
    ));
}

/// Tests foreground removal with --no-delete-branch on an integrated branch.
/// The hint should show "Branch integrated (reason); retained with --no-delete-branch"
#[rstest]
fn test_remove_foreground_no_delete_branch(mut repo: TestRepo) {
    // Create a worktree (integrated - same commit as main)
    let _worktree_path = repo.add_worktree("feature-fg-keep");

    // Remove with both --foreground and --no-delete-branch
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--foreground", "--no-delete-branch", "feature-fg-keep"],
        None
    ));
}

/// Tests foreground removal with --no-delete-branch on an unmerged branch.
/// No hint needed since the flag had no effect (branch wouldn't be deleted anyway).
#[rstest]
fn test_remove_foreground_no_delete_branch_unmerged(mut repo: TestRepo) {
    // Create a worktree with an unmerged commit
    let worktree_path = repo.add_worktree("feature-fg-unmerged-keep");

    // Add a commit to the feature branch that's not in main
    std::fs::write(worktree_path.join("feature.txt"), "new feature").unwrap();
    repo.git_command()
        .args(["add", "feature.txt"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add feature"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();

    // Go back to main
    repo.git_command().args(["checkout", "main"]).run().unwrap();

    // Remove with both --foreground and --no-delete-branch
    // No hint because:
    // - Branch is unmerged (wouldn't be deleted anyway)
    // - --no-delete-branch had no effect
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &[
            "--foreground",
            "--no-delete-branch",
            "feature-fg-unmerged-keep",
        ],
        None
    ));
}

#[rstest]
fn test_remove_no_delete_branch(mut repo: TestRepo) {
    // Create a worktree (integrated - same commit as main)
    let _worktree_path = repo.add_worktree("feature-keep");

    // Remove worktree but keep the branch using --no-delete-branch flag
    // Since branch is integrated, the flag has an effect - hint explains this
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--no-delete-branch", "feature-keep"],
        None
    ));
}

/// `[remove] delete-branch = false` in user config makes `wt remove` keep the
/// branch by default — equivalent to passing `--no-delete-branch` every time.
#[rstest]
fn test_remove_config_delete_branch_false_keeps_branch(mut repo: TestRepo) {
    repo.write_test_config(
        r#"[remove]
delete-branch = false
"#,
    );
    let _worktree_path = repo.add_worktree("feature-config-keep");

    let output = repo
        .wt_command()
        .args(["remove", "--foreground", "feature-config-keep"])
        .output()
        .expect("wt remove should run");
    assert!(
        output.status.success(),
        "wt remove failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Branch should still exist because config kept it.
    let branches = repo
        .git_command()
        .args(["branch", "--list", "feature-config-keep"])
        .run()
        .unwrap()
        .stdout;
    assert!(
        String::from_utf8_lossy(&branches).contains("feature-config-keep"),
        "branch should be retained when [remove] delete-branch = false; got: {}",
        String::from_utf8_lossy(&branches),
    );
}

/// `--delete-branch` on the command line overrides
/// `[remove] delete-branch = false` from config.
#[rstest]
fn test_remove_cli_delete_branch_overrides_config(mut repo: TestRepo) {
    repo.write_test_config(
        r#"[remove]
delete-branch = false
"#,
    );
    let _worktree_path = repo.add_worktree("feature-cli-override");

    let output = repo
        .wt_command()
        .args([
            "remove",
            "--foreground",
            "--delete-branch",
            "feature-cli-override",
        ])
        .output()
        .expect("wt remove should run");
    assert!(
        output.status.success(),
        "wt remove failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let branches = repo
        .git_command()
        .args(["branch", "--list", "feature-cli-override"])
        .run()
        .unwrap()
        .stdout;
    assert!(
        !String::from_utf8_lossy(&branches).contains("feature-cli-override"),
        "branch should be deleted when --delete-branch overrides config; got: {}",
        String::from_utf8_lossy(&branches),
    );
}

#[rstest]
fn test_remove_cli_delete_branch_force_overrides_config(mut repo: TestRepo) {
    repo.write_test_config(
        r#"[remove]
delete-branch = false
"#,
    );
    let worktree_path = repo.add_worktree("feature-cli-force-override");
    std::fs::write(worktree_path.join("feature.txt"), "unmerged change").unwrap();
    repo.git_command()
        .args(["add", "feature.txt"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add unmerged change"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();

    let output = repo
        .wt_command()
        .args([
            "remove",
            "--foreground",
            "--delete-branch",
            "-D",
            "feature-cli-force-override",
        ])
        .output()
        .expect("wt remove should run");
    assert!(
        output.status.success(),
        "wt remove failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let branches = repo
        .git_command()
        .args(["branch", "--list", "feature-cli-force-override"])
        .run()
        .unwrap()
        .stdout;
    assert!(branches.is_empty(), "force-deleted branch should be gone");
}

#[rstest]
fn test_remove_force_delete_with_config_false_suggests_override(repo: TestRepo) {
    repo.write_test_config(
        r#"[remove]
delete-branch = false
"#,
    );
    let output = repo
        .wt_command()
        .args(["remove", "-D", "nonexistent"])
        .output()
        .expect("wt remove should run");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("use --delete-branch to override it"),
        "{stderr}"
    );
}

#[rstest]
fn test_remove_no_delete_branch_unmerged(mut repo: TestRepo) {
    // Create a worktree with an unmerged commit
    let worktree_path = repo.add_worktree("feature-unmerged-keep");

    // Add a commit to the feature branch that's not in main
    std::fs::write(worktree_path.join("feature.txt"), "new feature").unwrap();
    repo.git_command()
        .args(["add", "feature.txt"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add feature"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();

    // Go back to main before removing
    repo.git_command().args(["checkout", "main"]).run().unwrap();

    // Remove worktree with --no-delete-branch flag
    // Since branch is unmerged, the flag has no effect - no hint shown
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--no-delete-branch", "feature-unmerged-keep"],
        None
    ));
}

#[rstest]
fn test_remove_branch_only_merged(repo: TestRepo) {
    // Create a branch from main without a worktree (already merged)
    repo.git_command()
        .args(["branch", "feature-merged"])
        .run()
        .unwrap();

    // Remove the branch (no worktree exists)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-merged"],
        None
    ));
}

#[rstest]
fn test_remove_branch_only_unmerged(repo: TestRepo) {
    // Create a branch with a unique commit (not in main)
    repo.git_command()
        .args(["branch", "feature-unmerged"])
        .run()
        .unwrap();

    // Add a commit to the branch that's not in main
    repo.git_command()
        .args(["checkout", "feature-unmerged"])
        .run()
        .unwrap();
    std::fs::write(repo.root_path().join("feature.txt"), "new feature").unwrap();
    repo.git_command()
        .args(["add", "feature.txt"])
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add feature"])
        .run()
        .unwrap();
    repo.git_command().args(["checkout", "main"]).run().unwrap();

    // Try to remove the branch (no worktree exists, branch not merged)
    // Branch deletion should fail but not error
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-unmerged"],
        None
    ));
}

/// `diff.relative` limits porcelain `git diff` to the cwd. With it set, running
/// `wt remove` from a subdirectory made a branch whose changes sat outside that
/// subdirectory look integrated, and the branch was deleted.
#[rstest]
fn test_remove_branch_only_unmerged_from_subdirectory_with_diff_relative(repo: TestRepo) {
    repo.run_git(&["switch", "--create", "feature-unmerged"]);
    fs::write(repo.root_path().join("feature.txt"), "new feature").unwrap();
    repo.run_git(&["add", "feature.txt"]);
    repo.run_git(&["commit", "--message", "Add feature"]);
    repo.run_git(&["checkout", "main"]);
    repo.run_git(&["config", "diff.relative", "true"]);
    let subdir = repo.root_path().join("subdir");
    fs::create_dir(&subdir).unwrap();

    let output = make_snapshot_cmd(&repo, "remove", &["feature-unmerged"], Some(&subdir))
        .output()
        .unwrap();

    let branch = repo
        .git_command()
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/heads/feature-unmerged",
        ])
        .run()
        .unwrap();
    assert!(
        branch.status.success(),
        "unmerged branch must survive; wt remove said: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[rstest]
fn test_remove_branch_only_force_delete(repo: TestRepo) {
    // Create a branch with a unique commit (not in main)
    repo.git_command()
        .args(["branch", "feature-force"])
        .run()
        .unwrap();

    // Add a commit to the branch that's not in main
    repo.git_command()
        .args(["checkout", "feature-force"])
        .run()
        .unwrap();
    std::fs::write(repo.root_path().join("feature.txt"), "new feature").unwrap();
    repo.git_command()
        .args(["add", "feature.txt"])
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add feature"])
        .run()
        .unwrap();
    repo.git_command().args(["checkout", "main"]).run().unwrap();

    // Force delete the branch (no worktree exists)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--force-delete", "feature-force"],
        None
    ));
}

///
/// When in detached HEAD, we should still be able to remove the current worktree
/// using path-based removal (no branch deletion).
#[rstest]
fn test_remove_from_detached_head_in_worktree(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-detached");

    // Detach HEAD in the worktree
    repo.detach_head_in_worktree("feature-detached");

    // Run remove from within the detached worktree (should still work)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &[],
        Some(&worktree_path)
    ));
}

///
/// Covers the foreground detached HEAD code path in handlers.rs.
/// The output should be "✓ Removed worktree (detached HEAD, no branch to delete)".
///
/// Ignored on Windows: subprocess tests stay in the worktree, causing file locking errors.
#[rstest]
#[cfg_attr(windows, ignore)]
fn test_remove_foreground_detached_head(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-detached-fg");

    // Detach HEAD in the worktree
    repo.detach_head_in_worktree("feature-detached-fg");

    // Run foreground remove from within the detached worktree
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--foreground"],
        Some(&worktree_path)
    ));
}

///
/// This should behave identically to `wt remove` (no args) - path-based removal
/// without branch deletion. The `@` symbol refers to the current worktree.
#[rstest]
fn test_remove_at_from_detached_head_in_worktree(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-detached-at");

    // Detach HEAD in the worktree
    repo.detach_head_in_worktree("feature-detached-at");

    // Run `wt remove @` from within the detached worktree (should behave same as no args)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["@"],
        Some(&worktree_path)
    ));
}

///
/// This simulates a squash merge workflow where:
/// - Feature branch has commits ahead of main
/// - Main is updated (e.g., via squash merge on GitHub) with the same content
/// - Branch is NOT an ancestor of main, but tree SHAs match
/// - Branch should be deleted because content is integrated
#[rstest]
fn test_remove_branch_matching_tree_content(repo: TestRepo) {
    // Create a feature branch from main
    repo.git_command()
        .args(["branch", "feature-squashed"])
        .run()
        .unwrap();

    // On feature branch: add a file
    repo.git_command()
        .args(["checkout", "feature-squashed"])
        .run()
        .unwrap();
    std::fs::write(repo.root_path().join("feature.txt"), "squash content").unwrap();
    repo.git_command()
        .args(["add", "feature.txt"])
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add feature (on feature branch)"])
        .run()
        .unwrap();

    // On main: add the same file with same content (simulates squash merge result)
    repo.git_command().args(["checkout", "main"]).run().unwrap();
    std::fs::write(repo.root_path().join("feature.txt"), "squash content").unwrap();
    repo.git_command()
        .args(["add", "feature.txt"])
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add feature (squash merged)"])
        .run()
        .unwrap();

    // Verify the setup: feature-squashed is NOT an ancestor of main (different commits)
    let is_ancestor = repo
        .git_command()
        .args(["merge-base", "--is-ancestor", "feature-squashed", "main"])
        .run()
        .unwrap();
    assert!(
        !is_ancestor.status.success(),
        "feature-squashed should NOT be an ancestor of main"
    );

    // Verify: tree SHAs should match
    let feature_tree = String::from_utf8(
        repo.git_command()
            .args(["rev-parse", "feature-squashed^{tree}"])
            .run()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let main_tree = String::from_utf8(
        repo.git_command()
            .args(["rev-parse", "main^{tree}"])
            .run()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(
        feature_tree.trim(),
        main_tree.trim(),
        "Tree SHAs should match (same content)"
    );

    // Remove the branch - should succeed because tree content matches main
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-squashed"],
        None
    ));
}
///
/// This test documents the expected behavior:
/// 1. Linked worktrees can be removed (whether from within them or from elsewhere)
/// 2. The main worktree cannot be removed under any circumstances
/// 3. This is true regardless of which branch is checked out in the main worktree
///
/// Skipped on Windows: Tests run as subprocesses which can't change directory via shell
/// integration. Real users are fine - shell integration cds to main before removing.
/// But subprocess tests stay in the worktree, causing Windows file locking errors.
#[rstest]
#[cfg_attr(windows, ignore)]
fn test_remove_main_worktree_vs_linked_worktree(mut repo: TestRepo) {
    // Create a linked worktree
    let linked_wt_path = repo.add_worktree("feature");

    // Part 1: Verify linked worktree CAN be removed (from within it)
    // Use --foreground to ensure removal completes before creating next worktree
    assert_cmd_snapshot!(
        "remove_main_vs_linked__from_linked_succeeds",
        make_snapshot_cmd(&repo, "remove", &["--foreground"], Some(&linked_wt_path))
    );

    // Part 2: Recreate the linked worktree for the next test
    let _linked_wt_path = repo.add_worktree("feature2");

    // Part 3: Verify linked worktree CAN be removed (from main, by name)
    assert_cmd_snapshot!(
        "remove_main_vs_linked__from_main_by_name_succeeds",
        make_snapshot_cmd(&repo, "remove", &["feature2"], None)
    );

    // Part 4: Verify main worktree CANNOT be removed (from main, on default branch)
    assert_cmd_snapshot!(
        "remove_main_vs_linked__main_on_default_fails",
        make_snapshot_cmd(&repo, "remove", &[], None)
    );

    // Part 5: Create a feature branch IN the main worktree, verify STILL cannot remove
    repo.run_git(&["switch", "-c", "feature-in-main"]);

    assert_cmd_snapshot!(
        "remove_main_vs_linked__main_on_feature_fails",
        make_snapshot_cmd(&repo, "remove", &[], None)
    );

    // Part 6: Verify main worktree CANNOT be removed by name from a linked worktree
    // Switch back to main branch in main worktree, then create a new linked worktree
    repo.run_git(&["switch", "main"]);

    let linked_for_test = repo.add_worktree("test-from-linked");
    assert_cmd_snapshot!(
        "remove_main_vs_linked__main_by_name_from_linked_fails",
        make_snapshot_cmd(&repo, "remove", &["main"], Some(&linked_for_test))
    );
}

/// Removing the default branch worktree should be refused — the default branch
/// is the integration target, not something to remove.
///
/// This requires a bare repo setup since you can't have a linked worktree for the default
/// branch in a normal repo (the main worktree already has it checked out).
#[test]
fn test_remove_default_branch_refused() {
    let test = BareRepoTest::new();

    // Create worktrees for main and feature branches
    let main_worktree = test.create_worktree("main", "main");
    test.commit_in(&main_worktree, "Initial commit on main");
    let feature_worktree = test.create_worktree("feature", "feature");

    let settings = setup_temp_snapshot_settings(test.temp_path());

    // Without -D: should fail
    settings.bind(|| {
        let mut cmd = test.wt_command();
        cmd.args(["remove", "--foreground", "main"])
            .current_dir(&feature_worktree);

        assert_cmd_snapshot!("remove_default_branch_refused", cmd);
    });

    // With -D: should succeed (user explicitly force-deletes)
    settings.bind(|| {
        let mut cmd = test.wt_command();
        cmd.args(["remove", "--foreground", "-D", "main"])
            .current_dir(&feature_worktree);

        assert_cmd_snapshot!("remove_default_branch_force_delete", cmd);
    });
}

/// BranchOnly path: when the default branch has no worktree (directory deleted),
/// removal should be refused without -D, and allowed with -D.
#[test]
fn test_remove_default_branch_branch_only() {
    let test = BareRepoTest::new();

    let main_worktree = test.create_worktree("main", "main");
    test.commit_in(&main_worktree, "Initial commit on main");
    let feature_worktree = test.create_worktree("feature", "feature");

    // Delete main worktree directory so it becomes a BranchOnly removal
    std::fs::remove_dir_all(&main_worktree).unwrap();

    let settings = setup_temp_snapshot_settings(test.temp_path());

    // Without -D: should be refused
    settings.bind(|| {
        let mut cmd = test.wt_command();
        cmd.args(["remove", "main"]).current_dir(&feature_worktree);

        assert_cmd_snapshot!("remove_default_branch_branch_only_refused", cmd);
    });

    // With -D: should succeed (force-delete the default branch)
    settings.bind(|| {
        let mut cmd = test.wt_command();
        cmd.args(["remove", "-D", "main"])
            .current_dir(&feature_worktree);

        assert_cmd_snapshot!("remove_default_branch_branch_only_force_delete", cmd);
    });
}

///
/// This tests the scenario:
/// 1. Create feature branch from main and make changes (file A)
/// 2. Squash-merge feature into main (main now has A via squash commit)
/// 3. Main advances with more commits (file B)
/// 4. Try to remove feature
///
/// The branch should be detected as integrated because its content (A) is
/// already in main, even though main has additional content (B).
///
/// This is detected via merge simulation: `git merge-tree --write-tree main feature`
/// produces the same tree as main, meaning merging feature would add nothing.
#[rstest]
fn test_remove_squash_merged_then_main_advanced(repo: TestRepo) {
    // Create feature branch
    repo.git_command()
        .args(["checkout", "-b", "feature-squash"])
        .run()
        .unwrap();

    // Make changes on feature branch (file A)
    std::fs::write(repo.root_path().join("feature-a.txt"), "feature content").unwrap();
    repo.git_command()
        .args(["add", "feature-a.txt"])
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add feature A"])
        .run()
        .unwrap();

    // Go back to main
    repo.git_command().args(["checkout", "main"]).run().unwrap();

    // Squash merge feature into main (simulating GitHub squash merge)
    // This creates a NEW commit on main with the same content changes
    std::fs::write(repo.root_path().join("feature-a.txt"), "feature content").unwrap();
    repo.git_command()
        .args(["add", "feature-a.txt"])
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add feature A (squash merged)"])
        .run()
        .unwrap();

    // Main advances with another commit (file B)
    std::fs::write(repo.root_path().join("main-b.txt"), "main content").unwrap();
    repo.git_command()
        .args(["add", "main-b.txt"])
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Main advances with B"])
        .run()
        .unwrap();

    // Verify setup: feature-squash is NOT an ancestor of main (squash creates different SHAs)
    let is_ancestor = repo
        .git_command()
        .args(["merge-base", "--is-ancestor", "feature-squash", "main"])
        .run()
        .unwrap();
    assert!(
        !is_ancestor.status.success(),
        "feature-squash should NOT be an ancestor of main (squash merge)"
    );

    // Verify setup: trees don't match (main has file B that feature doesn't)
    let feature_tree = String::from_utf8(
        repo.git_command()
            .args(["rev-parse", "feature-squash^{tree}"])
            .run()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let main_tree = String::from_utf8(
        repo.git_command()
            .args(["rev-parse", "main^{tree}"])
            .run()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_ne!(
        feature_tree.trim(),
        main_tree.trim(),
        "Tree SHAs should differ (main has file B that feature doesn't)"
    );

    // Remove the feature branch - should succeed because content is integrated
    // (detected via merge simulation using git merge-tree)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-squash"],
        None
    ));
}

/// Squash merge where target later modifies the SAME files (#1818).
///
/// This is the scenario from issue #1818:
///   1. Branch modifies file A
///   2. Squash-merge lands on main (file A matches branch content)
///   3. Main later modifies file A again (advancing past the squash merge)
///   4. `wt remove` should still detect integration
///
/// Previous behavior: `git merge-tree --write-tree` conflicts on file A because
/// both sides changed it, and the code conservatively treats conflicts as
/// "not integrated". The fix uses patch-id matching as a fallback.
#[rstest]
fn test_remove_squash_merged_then_same_files_modified(repo: TestRepo) {
    // Create feature branch
    repo.git_command()
        .args(["checkout", "-b", "feature-squash-conflict"])
        .run()
        .unwrap();

    // Make changes on feature branch (file A)
    std::fs::write(repo.root_path().join("feature-a.txt"), "feature content").unwrap();
    repo.git_command()
        .args(["add", "feature-a.txt"])
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add feature A"])
        .run()
        .unwrap();

    // Go back to main
    repo.git_command().args(["checkout", "main"]).run().unwrap();

    // Squash merge feature into main (simulating GitHub squash merge)
    std::fs::write(repo.root_path().join("feature-a.txt"), "feature content").unwrap();
    repo.git_command()
        .args(["add", "feature-a.txt"])
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Add feature A (squash merged)"])
        .run()
        .unwrap();

    // Main advances by modifying the SAME file (the key difference from the previous test)
    std::fs::write(
        repo.root_path().join("feature-a.txt"),
        "feature content\nplus more changes on main",
    )
    .unwrap();
    repo.git_command()
        .args(["add", "feature-a.txt"])
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "Main advances same file"])
        .run()
        .unwrap();

    // Verify setup: merge-tree would conflict (this is the scenario from #1818)
    let merge_tree_result = repo
        .git_command()
        .args([
            "merge-tree",
            "--write-tree",
            "main",
            "feature-squash-conflict",
        ])
        .run()
        .unwrap();
    assert!(
        !merge_tree_result.status.success(),
        "merge-tree should report conflicts (both sides modified feature-a.txt)"
    );

    // Remove the feature branch - should succeed because content is integrated
    // (detected via patch-id fallback when merge-tree conflicts)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-squash-conflict"],
        None
    ));
}

/// Simulate a GitHub squash merge: push feature to origin, squash-merge on
/// the remote side (via a temporary clone), fetch locally, then `wt remove`.
///
/// This is the exact workflow that users hit:
///   1. Create worktree, commit, push, open PR
///   2. Squash-merge on GitHub
///   3. `git fetch` locally
///   4. `wt remove <branch>` — should detect integration via origin/main
///
/// `integration_reason` ORs over local `main` and `origin/main` so the squash
/// merge on `origin/main` (ahead of local `main` after fetch) is detected.
#[rstest]
fn test_remove_squash_merged_on_remote(#[from(repo_with_remote)] repo: TestRepo) {
    let remote_path = repo.remote_path().unwrap();

    // Create a feature branch with multiple commits (realistic PR)
    repo.run_git(&["checkout", "-b", "feature-remote-squash"]);
    std::fs::write(repo.root_path().join("feature.txt"), "initial").unwrap();
    repo.run_git(&["add", "feature.txt"]);
    repo.run_git(&["commit", "-m", "Add feature file"]);
    std::fs::write(repo.root_path().join("feature.txt"), "revised").unwrap();
    repo.run_git(&["add", "feature.txt"]);
    repo.run_git(&["commit", "-m", "Revise feature"]);
    std::fs::write(repo.root_path().join("feature.txt"), "final version").unwrap();
    repo.run_git(&["add", "feature.txt"]);
    repo.run_git(&["commit", "-m", "Finalize feature"]);
    repo.run_git(&["push", "-u", "origin", "feature-remote-squash"]);

    // Go back to main locally (don't pull — local main stays behind)
    repo.run_git(&["checkout", "main"]);

    // Simulate GitHub squash merge: clone the bare remote into a temp dir,
    // squash-merge there, push back to the bare remote
    let github_sim = repo.home_path().join("github-sim");
    repo.run_git_in(
        repo.home_path(),
        &["clone", remote_path.to_str().unwrap(), "github-sim"],
    );
    // Squash merge feature into main (like GitHub's "Squash and merge" button)
    repo.run_git_in(
        &github_sim,
        &["merge", "--squash", "origin/feature-remote-squash"],
    );
    repo.run_git_in(&github_sim, &["commit", "-m", "Add feature (#1)"]);
    // Push the squash merge back to the bare remote
    repo.run_git_in(&github_sim, &["push", "origin", "main"]);

    // Fetch locally — origin/main now has the squash merge, local main does not
    repo.run_git(&["fetch", "origin"]);

    // Verify setup: local main is behind origin/main
    let local_main = repo.git_output(&["rev-parse", "main"]);
    let origin_main = repo.git_output(&["rev-parse", "origin/main"]);
    assert_ne!(
        local_main, origin_main,
        "local main should be behind origin/main"
    );

    // Remove the feature branch — should detect as integrated via origin/main
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-remote-squash"],
        None
    ));
}

/// Like `test_remove_squash_merged_on_remote`, but local `main` also advances
/// with a local-only commit after the fetch. Integration should still be
/// detected via `origin/main`.
#[rstest]
fn test_remove_squash_merged_on_remote_when_local_main_diverged(
    #[from(repo_with_remote)] repo: TestRepo,
) {
    let remote_path = repo.remote_path().unwrap();

    repo.run_git(&["checkout", "-b", "feature-remote-squash-diverged"]);
    std::fs::write(repo.root_path().join("feature-diverged.txt"), "initial").unwrap();
    repo.run_git(&["add", "feature-diverged.txt"]);
    repo.run_git(&["commit", "-m", "Add diverged feature"]);
    std::fs::write(
        repo.root_path().join("feature-diverged.txt"),
        "final version",
    )
    .unwrap();
    repo.run_git(&["add", "feature-diverged.txt"]);
    repo.run_git(&["commit", "-m", "Finalize diverged feature"]);
    repo.run_git(&["push", "-u", "origin", "feature-remote-squash-diverged"]);
    repo.run_git(&["checkout", "main"]);

    // Simulate a remote squash merge.
    let github_sim = repo.home_path().join("github-sim-diverged");
    repo.run_git_in(
        repo.home_path(),
        &[
            "clone",
            remote_path.to_str().unwrap(),
            "github-sim-diverged",
        ],
    );
    repo.run_git_in(
        &github_sim,
        &["merge", "--squash", "origin/feature-remote-squash-diverged"],
    );
    repo.run_git_in(&github_sim, &["commit", "-m", "Add diverged feature (#3)"]);
    repo.run_git_in(&github_sim, &["push", "origin", "main"]);

    // Fetch the remote squash merge, then create a local-only commit on main so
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

    let local_behind_remote = repo
        .git_command()
        .args(["merge-base", "--is-ancestor", "main", "origin/main"])
        .run()
        .unwrap();
    assert!(
        !local_behind_remote.status.success(),
        "local main should not be an ancestor of origin/main in diverged state"
    );

    let remote_behind_local = repo
        .git_command()
        .args(["merge-base", "--is-ancestor", "origin/main", "main"])
        .run()
        .unwrap();
    assert!(
        !remote_behind_local.status.success(),
        "origin/main should not be an ancestor of local main in diverged state"
    );

    let output = make_snapshot_cmd(&repo, "remove", &["feature-remote-squash-diverged"], None)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();

    assert!(
        stderr.contains("Removed branch feature-remote-squash-diverged"),
        "expected branch to be removed once origin/main contains the squash merge\nstderr:\n{stderr}",
    );
    assert!(
        stderr.contains("origin/main"),
        "expected remove output to mention origin/main as the integration target\nstderr:\n{stderr}",
    );

    let branch_still_exists = repo
        .git_command()
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/heads/feature-remote-squash-diverged",
        ])
        .run()
        .unwrap();
    assert!(
        !branch_still_exists.status.success(),
        "feature branch should be deleted after successful remove"
    );
}

/// Like `test_remove_squash_merged_on_remote`, but main advances on the
/// remote after the squash merge.
/// Tests that `MergeAddsNothing` detection works through origin/main.
#[rstest]
fn test_remove_squash_merged_on_remote_then_advanced(#[from(repo_with_remote)] repo: TestRepo) {
    let remote_path = repo.remote_path().unwrap();

    // Create a feature branch with multiple commits (realistic PR)
    repo.run_git(&["checkout", "-b", "feature-remote-squash2"]);
    std::fs::write(repo.root_path().join("feature2.txt"), "draft").unwrap();
    repo.run_git(&["add", "feature2.txt"]);
    repo.run_git(&["commit", "-m", "WIP: start feature 2"]);
    std::fs::write(repo.root_path().join("feature2.txt"), "done").unwrap();
    repo.run_git(&["add", "feature2.txt"]);
    repo.run_git(&["commit", "-m", "Complete feature 2"]);
    repo.run_git(&["push", "-u", "origin", "feature-remote-squash2"]);

    // Go back to main locally
    repo.run_git(&["checkout", "main"]);

    // Simulate GitHub: squash merge, then main advances with another commit
    let github_sim = repo.home_path().join("github-sim2");
    repo.run_git_in(
        repo.home_path(),
        &["clone", remote_path.to_str().unwrap(), "github-sim2"],
    );
    repo.run_git_in(
        &github_sim,
        &["merge", "--squash", "origin/feature-remote-squash2"],
    );
    repo.run_git_in(&github_sim, &["commit", "-m", "Add feature 2 (#2)"]);
    // Main advances with another commit after the squash merge
    std::fs::write(github_sim.join("other.txt"), "other content").unwrap();
    repo.run_git_in(&github_sim, &["add", "other.txt"]);
    repo.run_git_in(&github_sim, &["commit", "-m", "Unrelated commit"]);
    repo.run_git_in(&github_sim, &["push", "origin", "main"]);

    // Fetch locally
    repo.run_git(&["fetch", "origin"]);

    // Verify setup: local main is behind origin/main
    let local_main = repo.git_output(&["rev-parse", "main"]);
    let origin_main = repo.git_output(&["rev-parse", "origin/main"]);
    assert_ne!(
        local_main, origin_main,
        "local main should be behind origin/main"
    );

    // Remove the feature branch — should detect as integrated via origin/main
    // even though origin/main has advanced past the squash merge
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-remote-squash2"],
        None
    ));
}

/// Like `test_remove_squash_merged_on_remote`, but with a **worktree** (not just
/// a branch). Tests that the worktree-removal path displays the effective target
/// (`origin/main`) rather than the local default branch when upstream is ahead.
#[rstest]
fn test_remove_worktree_squash_merged_on_remote(#[from(repo_with_remote)] mut repo: TestRepo) {
    let remote_path = repo.remote_path().unwrap().to_path_buf();

    // Create a worktree for the feature branch
    let _wt_path = repo.add_worktree("feature-wt-squash");
    let wt_path = repo.worktrees["feature-wt-squash"].clone();
    std::fs::write(wt_path.join("feature-wt.txt"), "feature content").unwrap();
    repo.run_git_in(&wt_path, &["add", "feature-wt.txt"]);
    repo.run_git_in(&wt_path, &["commit", "-m", "Add feature"]);
    repo.run_git_in(&wt_path, &["push", "-u", "origin", "feature-wt-squash"]);

    // Simulate GitHub squash merge on the remote
    let github_sim = repo.home_path().join("github-sim-wt");
    repo.run_git_in(
        repo.home_path(),
        &["clone", remote_path.to_str().unwrap(), "github-sim-wt"],
    );
    repo.run_git_in(
        &github_sim,
        &["merge", "--squash", "origin/feature-wt-squash"],
    );
    repo.run_git_in(&github_sim, &["commit", "-m", "Add feature (#1)"]);
    repo.run_git_in(&github_sim, &["push", "origin", "main"]);

    // Fetch locally — origin/main now has the squash merge, local main does not
    repo.run_git(&["fetch", "origin"]);

    // Remove the worktree — should show origin/main as the integration target
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-wt-squash"],
        None
    ));
}

// ============================================================================
// Pre-Remove Hook Tests
// ============================================================================

#[rstest]
fn test_pre_remove_hook_executes(mut repo: TestRepo) {
    // Create project config with pre-remove hook
    repo.write_project_config(r#"pre-remove = "echo 'About to remove worktree'""#);
    repo.commit("Add config");

    // Pre-approve the command
    repo.write_test_approvals(
        r#"[projects."../origin"]
approved-commands = ["echo 'About to remove worktree'"]
"#,
    );

    // Create a worktree to remove
    let _worktree_path = repo.add_worktree("feature-hook");

    // Remove with --foreground to ensure synchronous execution
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--foreground", "feature-hook"],
        None
    ));
}

#[rstest]
fn test_pre_remove_hook_template_variables(mut repo: TestRepo) {
    // Create project config with template variables
    repo.write_project_config(
        r#"pre-remove = [
    {branch = "echo 'Branch: {{ branch }}'"},
    {worktree = "echo 'Worktree: {{ worktree_path }}'"},
    {worktree_name = "echo 'Name: {{ worktree_name }}'"},
]
"#,
    );
    repo.commit("Add config with templates");

    // Pre-approve the commands (templates match what's shown in prompts)
    repo.write_test_approvals(
        r#"[projects."../origin"]
approved-commands = [
    "echo 'Branch: {{ branch }}'",
    "echo 'Worktree: {{ worktree_path }}'",
    "echo 'Name: {{ worktree_name }}'",
]
"#,
    );

    // Create a worktree to remove
    let _worktree_path = repo.add_worktree("feature-templates");

    // Remove with --foreground
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--foreground", "feature-templates"],
        None
    ));
}

#[rstest]
fn test_pre_remove_hook_runs_in_background_mode(mut repo: TestRepo) {
    use crate::common::wait_for_file;

    // Create a marker file that the hook will create
    let marker_file = repo.root_path().join("hook-ran.txt");

    // Create project config with hook that creates a file
    repo.write_project_config(&format!(
        r#"pre-remove = "echo 'hook ran' > {}""#,
        marker_file.to_slash_lossy()
    ));
    repo.commit("Add config");

    // Pre-approve the command
    repo.write_test_config(r#"worktree-path = "../{{ repo }}.{{ branch }}""#);
    repo.write_test_approvals(&format!(
        r#"[projects."../origin"]
approved-commands = ["echo 'hook ran' > {}"]
"#,
        marker_file.to_slash_lossy()
    ));

    // Create a worktree to remove
    let _worktree_path = repo.add_worktree("feature-bg");

    // Remove in background mode (default)
    let mut cmd = repo.wt_command();
    cmd.args(["remove", "feature-bg"]).output().unwrap();

    // Wait for the hook to create the marker file
    wait_for_file(&marker_file);

    // Marker file SHOULD exist - pre-remove hooks run before background removal starts
    assert!(
        marker_file.exists(),
        "Pre-remove hook should run even in background mode"
    );
}

/// The final dirty-worktree gate holds on both execution paths.
///
/// Planning validates cleanliness before `pre-remove` runs, so a hook that
/// dirties the worktree can only be caught by the gate immediately before the
/// mutation — `stage_worktree_removal`'s, the one every path shares. The
/// background case is the load-bearing one: it's the default for `wt remove`,
/// and it stages the worktree by renaming it out from under the user, so a
/// missing gate there destroys the hook's output rather than refusing.
/// A refusal must neither report removal nor run post-remove teardown.
#[rstest]
#[case::foreground(&["--foreground"], false)]
#[case::background(&[], false)]
#[case::detached_background(&[], true)]
fn test_pre_remove_hook_dirtying_worktree_blocks_remove(
    mut repo: TestRepo,
    #[case] execution_args: &[&str],
    #[case] detached: bool,
) {
    let post_remove_marker = repo.root_path().join("post-remove-ran.txt");
    repo.write_project_config(&format!(
        r#"pre-remove = 'echo dirty > hook-created.txt'
post-remove = 'echo removed > "{}"'
"#,
        post_remove_marker.to_slash_lossy(),
    ));
    repo.commit("Add config");

    let worktree_path = repo.add_worktree("feature-hook-dirties");
    if detached {
        repo.detach_head_in_worktree("feature-hook-dirties");
    }
    let output = repo
        .wt_command()
        .args(["remove", "--yes", "--format=json"])
        .args(execution_args)
        .arg(&worktree_path)
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "remove should fail after pre-remove dirties the worktree; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        worktree_path.exists(),
        "worktree must be preserved when the post-hook clean check fails"
    );
    assert!(
        worktree_path.join("hook-created.txt").exists(),
        "hook-created file should remain recoverable in the worktree"
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json, serde_json::json!([]), "no removal completed");
    // Post-remove is approved and would run in the surviving primary worktree.
    // Allow a wrongly scheduled background hook time to create its marker.
    std::thread::sleep(SLEEP_FOR_ABSENCE_CHECK);
    assert!(
        !post_remove_marker.exists(),
        "post-remove must not run when removal was refused"
    );
}

#[rstest]
fn test_pre_remove_hook_new_commit_retains_branch_in_background_remove(mut repo: TestRepo) {
    use crate::common::wait_for_worktree_removed;

    let hook = "echo hook > late-commit.txt && git add late-commit.txt && git commit -m late-hook";
    repo.write_project_config(&format!(r#"pre-remove = "{hook}""#));
    repo.commit("Add config");
    repo.write_test_approvals(&format!(
        r#"[projects."../origin"]
approved-commands = ["{hook}"]
"#
    ));

    let worktree_path = repo.add_worktree("feature-hook-commit");
    let output = repo
        .wt_command()
        .args(["remove", "feature-hook-commit"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "remove should keep the worktree cleanup path successful; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    wait_for_worktree_removed(&worktree_path);

    let branch = repo
        .git_command()
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/feature-hook-commit",
        ])
        .run()
        .unwrap();
    assert!(
        branch.status.success(),
        "branch must be retained after a pre-remove hook adds an unintegrated commit"
    );
}

/// `pre-remove` resolves `.config/wt.toml` from the invoking worktree — the one
/// `wt remove` ran in — while its template context (`{{ branch }}` etc.) is the
/// removed worktree's. The removed worktree's own config is not consulted.
#[rstest]
fn test_pre_remove_hook_reads_invoking_worktree_config(mut repo: TestRepo) {
    use crate::common::wait_for_file_content;

    let worktree_path = repo.add_worktree("feature-local-hook");
    let marker_file = repo.root_path().join("pre-remove-ran.txt");
    let wrong_marker = repo.root_path().join("wrong-marker.txt");

    // A competing hook in the removed worktree, which must be ignored.
    std::fs::create_dir_all(worktree_path.join(".config")).unwrap();
    std::fs::write(
        worktree_path.join(".config/wt.toml"),
        format!(
            r#"pre-remove = "echo wrong > {}""#,
            wrong_marker.to_slash_lossy()
        ),
    )
    .unwrap();

    // The hook that should run lives in the invoking worktree (primary, cwd).
    // `{{ branch }}` proves it ran with the removed worktree's template context.
    repo.write_project_config(&format!(
        r#"pre-remove = "echo 'removed branch {{{{ branch }}}}' > {}""#,
        marker_file.to_slash_lossy()
    ));

    // `--force` because the removed worktree has an untracked `.config/wt.toml`;
    // `--yes` to skip the approval prompt.
    let output = repo
        .wt_command()
        .args([
            "remove",
            "--foreground",
            "--force",
            "--yes",
            "feature-local-hook",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt remove failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    wait_for_file_content(&marker_file);
    assert_eq!(
        std::fs::read_to_string(&marker_file).unwrap().trim(),
        "removed branch feature-local-hook",
        "pre-remove runs from the invoking worktree's config, with the removed worktree's branch"
    );
    assert!(
        !wrong_marker.exists(),
        "the removed worktree's own config must not be consulted"
    );
}

/// `post-remove` reads the invoking worktree's `.config/wt.toml`, snapshotted at
/// the gate — its template context (`{{ branch }}` etc.) is the removed
/// worktree's, gone by the time the hook runs. The removed worktree's own
/// config is not consulted.
#[rstest]
fn test_post_remove_hook_reads_invoking_worktree_config(mut repo: TestRepo) {
    use crate::common::wait_for_file_content;

    let worktree_path = repo.add_worktree("feature-local-hook");
    let marker_file = repo.root_path().join("post-remove-ran.txt");
    let wrong_marker = repo.root_path().join("wrong-marker.txt");

    // A competing hook in the removed worktree, which must be ignored.
    std::fs::create_dir_all(worktree_path.join(".config")).unwrap();
    std::fs::write(
        worktree_path.join(".config/wt.toml"),
        format!(
            r#"post-remove = "echo wrong > {}""#,
            wrong_marker.to_slash_lossy()
        ),
    )
    .unwrap();

    // The hook that should run lives in the invoking worktree (primary, cwd).
    // `{{ branch }}` proves it ran with the removed worktree's template context;
    // the marker outside the removed worktree survives the removal.
    repo.write_project_config(&format!(
        r#"post-remove = "echo 'post-remove of {{{{ branch }}}}' > {}""#,
        marker_file.to_slash_lossy()
    ));

    let output = repo
        .wt_command()
        .args([
            "remove",
            "--foreground",
            "--force",
            "--yes",
            "feature-local-hook",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt remove failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    wait_for_file_content(&marker_file);
    assert_eq!(
        std::fs::read_to_string(&marker_file).unwrap().trim(),
        "post-remove of feature-local-hook",
        "post-remove runs from the invoking worktree's config, snapshotted before removal"
    );
    assert!(
        !worktree_path.exists(),
        "feature worktree should be removed"
    );
    assert!(
        !wrong_marker.exists(),
        "the removed worktree's own config must not be consulted"
    );
}

/// A malformed `.config/wt.toml` in the invoking worktree makes `wt remove`
/// abort with the parse error in stderr — no silent fall-through to a different
/// config, and the worktree stays on disk so the user can fix it.
#[rstest]
fn test_remove_aborts_on_malformed_invoking_config(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-x");
    // Malformed config in the invoking worktree (primary, cwd).
    repo.write_project_config("this is not [ valid toml");

    let output = repo
        .wt_command()
        .args(["remove", "--foreground", "--force", "--yes", "feature-x"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "wt remove should abort on a malformed invoking-worktree config; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("wt.toml"),
        "error should name the offending config file; stderr:\n{stderr}"
    );
    assert!(
        worktree_path.exists(),
        "worktree should stay on disk so the user can fix the broken config"
    );
}

/// Removing a worktree with no project hooks must not touch approval state.
/// A malformed `approvals.toml` aborts only when there is a project command to
/// authorize; with an empty plan the gate never loads approvals (regression:
/// the plan rewrite briefly loaded `Approvals` unconditionally).
#[rstest]
fn test_remove_no_project_hooks_ignores_malformed_approvals(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-no-hooks");

    // No `.config/wt.toml` anywhere ⇒ the hook plan is empty. A broken
    // approvals file would only matter if there were a command to check.
    repo.write_test_approvals("this is not = = valid toml");

    let output = repo
        .wt_command()
        .args([
            "remove",
            "--foreground",
            "--force",
            "--yes",
            "feature-no-hooks",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "remove with no project hooks must not parse approvals.toml; stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("Failed to parse approvals"),
        "approvals must not be loaded for an empty plan; stderr:\n{stderr}"
    );
    assert!(
        !worktree_path.exists(),
        "feature worktree should be removed"
    );
}

#[rstest]
fn test_pre_remove_hook_failure_aborts(mut repo: TestRepo) {
    // Create project config with failing hook
    repo.write_project_config(r#"pre-remove = "exit 1""#);
    repo.commit("Add config");

    // Pre-approve the command
    repo.write_test_approvals(
        r#"[projects."../origin"]
approved-commands = ["exit 1"]
"#,
    );

    // Create a worktree to remove
    let worktree_path = repo.add_worktree("feature-fail");

    // Remove - should FAIL due to hook failure
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--foreground", "feature-fail"],
        None
    ));

    // Verify worktree was NOT removed (hook failure aborted removal)
    assert!(
        worktree_path.exists(),
        "Worktree should NOT be removed when hook fails"
    );
}

/// Pre-remove hook failure should NOT write cd directive.
/// Bug: cd directive was written before pre-remove hooks ran, so if hooks failed,
/// the shell would still cd to main_path even though the worktree wasn't removed.
#[rstest]
fn test_pre_remove_hook_failure_no_cd_directive(mut repo: TestRepo) {
    // Create project config with failing hook
    repo.write_project_config(r#"pre-remove = "exit 1""#);
    repo.commit("Add config");

    // Pre-approve the command
    repo.write_test_approvals(
        r#"[projects."../origin"]
approved-commands = ["exit 1"]
"#,
    );

    // Create a worktree to remove
    let worktree_path = repo.add_worktree("feature-cd-test");

    // Set up directive files
    let (cd_path, _guard) = directive_file();

    // Run remove from within the worktree (which would trigger cd to main if it worked)
    let mut cmd = repo.wt_command();
    cmd.args(["remove", "--foreground"]);
    cmd.current_dir(&worktree_path);
    configure_directive_file(&mut cmd, &cd_path);
    let output = cmd.output().unwrap();

    // Command should have failed (hook failure)
    assert!(
        !output.status.success(),
        "Remove should fail when pre-remove hook fails"
    );

    // CD file should be empty (no path written when hook fails)
    let cd_content = std::fs::read_to_string(&cd_path).unwrap_or_default();
    assert!(
        cd_content.trim().is_empty(),
        "CD file should be empty when hook fails, got: {}",
        cd_content
    );

    // Worktree should still exist
    assert!(
        worktree_path.exists(),
        "Worktree should NOT be removed when hook fails"
    );
}

#[rstest]
fn test_pre_remove_hook_not_for_branch_only(repo: TestRepo) {
    // Create a marker file that the hook would create
    let marker_file = repo.root_path().join("branch-only-hook.txt");

    // Create project config with hook
    repo.write_project_config(&format!(
        r#"pre-remove = "echo 'hook ran' > {}""#,
        marker_file.to_slash_lossy()
    ));
    repo.commit("Add config");

    // Pre-approve the command
    repo.write_test_config(r#"worktree-path = "../{{ repo }}.{{ branch }}""#);
    repo.write_test_approvals(&format!(
        r#"[projects."../origin"]
approved-commands = ["echo 'hook ran' > {}"]
"#,
        marker_file.to_slash_lossy()
    ));

    // Create a branch without a worktree
    repo.git_command()
        .args(["branch", "branch-only"])
        .run()
        .unwrap();

    // Remove the branch (no worktree)
    let output = repo
        .wt_command()
        .args(["remove", "branch-only"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "branch-only remove failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let branch = repo
        .git_command()
        .args(["rev-parse", "--verify", "--quiet", "refs/heads/branch-only"])
        .run()
        .unwrap();
    assert!(!branch.status.success(), "branch-only should be deleted");

    // Marker file should NOT exist - pre-remove hooks only run for worktree removal
    assert!(
        !marker_file.exists(),
        "Pre-remove hook should NOT run for branch-only removal"
    );
}

#[rstest]
fn test_pre_remove_hook_skipped_with_no_hooks(mut repo: TestRepo) {
    use std::thread;

    // Create a marker file that the hook would create
    let marker_file = repo.root_path().join("should-not-exist.txt");

    // Create project config with hook that creates a file
    repo.write_project_config(&format!(
        r#"pre-remove = "echo 'hook ran' > {}""#,
        marker_file.to_slash_lossy()
    ));
    repo.commit("Add config");

    // Pre-approve the command (even though it shouldn't run)
    repo.write_test_config(r#"worktree-path = "../{{ repo }}.{{ branch }}""#);
    repo.write_test_approvals(&format!(
        r#"[projects."../origin"]
approved-commands = ["echo 'hook ran' > {}"]
"#,
        marker_file.to_slash_lossy()
    ));

    // Create a worktree to remove
    let worktree_path = repo.add_worktree("feature-skip");

    // Remove with --no-hooks to skip hooks
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--foreground", "--no-hooks", "feature-skip"],
        None
    ));

    // Give a wrongly-spawned hook time to create its marker before asserting it didn't.
    thread::sleep(SLEEP_FOR_ABSENCE_CHECK);

    // Marker file should NOT exist - --no-hooks skips the hook
    assert!(
        !marker_file.exists(),
        "Pre-remove hook should NOT run with --no-hooks"
    );

    // Worktree should be removed (removal itself succeeds)
    assert!(
        !worktree_path.exists(),
        "Worktree should be removed even with --no-hooks"
    );
}

#[rstest]
fn test_remove_no_verify_deprecated_still_works(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-no-verify");

    // --no-verify is a deprecated alias for --no-hooks: still works, still
    // emits the shared deprecation warning that points at --no-hooks.
    let output = repo
        .wt_command()
        .args([
            "remove",
            "--foreground",
            "--yes",
            "--no-verify",
            "feature-no-verify",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--no-verify is deprecated"),
        "Expected deprecation warning in stderr: {stderr}"
    );
    assert!(
        stderr.contains("--no-hooks"),
        "Expected --no-hooks suggestion in stderr: {stderr}"
    );
    assert!(
        !worktree_path.exists(),
        "Worktree should be removed with --no-verify"
    );
}

///
/// Even when a worktree is in detached HEAD state (no branch), the pre-remove
/// hook should still execute.
///
/// Skipped on Windows: Tests run as subprocesses which can't change directory via shell
/// integration. Real users are fine - shell integration cds to main before removing.
/// But subprocess tests stay in the worktree, causing Windows file locking errors.
#[rstest]
#[cfg_attr(windows, ignore)]
fn test_pre_remove_hook_runs_for_detached_head(mut repo: TestRepo) {
    // Create marker file path in the repo root
    // Use short filename to avoid terminal line-wrapping differences between platforms
    // (macOS temp paths are ~60 chars vs Linux ~20 chars, affecting wrap points)
    let marker_file = repo.root_path().join("m.txt");
    let marker_path = marker_file.to_slash_lossy();

    // Create project config with pre-remove hook that creates a marker file
    repo.write_project_config(&format!(r#"pre-remove = "touch {marker_path}""#,));
    repo.commit("Add config");

    // Pre-approve the command
    repo.write_test_config(r#"worktree-path = "../{{ repo }}.{{ branch }}""#);
    repo.write_test_approvals(&format!(
        r#"[projects."../origin"]
approved-commands = ["touch {marker_path}"]
"#,
    ));

    // Create a worktree and detach HEAD
    let worktree_path = repo.add_worktree("feature-detached-hook");
    repo.detach_head_in_worktree("feature-detached-hook");

    // Remove with --foreground to ensure synchronous execution
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--foreground"],
        Some(&worktree_path)
    ));

    // Marker file should exist - hook ran
    assert!(
        marker_file.exists(),
        "Pre-remove hook should run for detached HEAD worktrees"
    );
}

///
/// This complements `test_pre_remove_hook_runs_for_detached_head` by verifying
/// the hook also runs when removal happens in background (the default).
#[rstest]
fn test_pre_remove_hook_runs_for_detached_head_background(mut repo: TestRepo) {
    // Create marker file path in the repo root
    let marker_file = repo.root_path().join("detached-bg-hook-marker.txt");

    // Create project config with pre-remove hook that creates a marker file
    let marker_path = marker_file.to_slash_lossy();
    repo.write_project_config(&format!(r#"pre-remove = "touch {marker_path}""#,));
    repo.commit("Add config");

    // Pre-approve the commands
    repo.write_test_config(r#"worktree-path = "../{{ repo }}.{{ branch }}""#);
    repo.write_test_approvals(&format!(
        r#"[projects."../origin"]
approved-commands = ["touch {marker_path}"]
"#,
    ));

    // Create a worktree and detach HEAD
    let worktree_path = repo.add_worktree("feature-detached-bg");
    repo.detach_head_in_worktree("feature-detached-bg");

    // Remove in background mode (default)
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &[],
        Some(&worktree_path)
    ));

    // Marker file should exist - hook ran before background spawn
    assert!(
        marker_file.exists(),
        "Pre-remove hook should run for detached HEAD worktrees in background mode"
    );
}

///
/// This is a non-snapshot test to avoid cross-platform line-wrapping differences
/// (macOS temp paths are ~60 chars vs Linux ~20 chars). The snapshot version
/// of this test (`test_pre_remove_hook_runs_for_detached_head`) verifies the hook runs;
/// this test verifies the specific template expansion behavior.
///
/// Skipped on Windows: Tests run as subprocesses which can't change directory via shell
/// integration. Real users are fine - shell integration cds to main before removing.
/// But subprocess tests stay in the worktree, causing Windows file locking errors.
#[rstest]
#[cfg_attr(windows, ignore)]
fn test_pre_remove_hook_branch_expansion_detached_head(mut repo: TestRepo) {
    // Create a file where the hook will write the branch template expansion
    let branch_file = repo.root_path().join("branch-expansion.txt");
    let branch_path = branch_file.to_slash_lossy();

    // Create project config with a hook that writes {{ branch }} to file,
    // guarded the way the hook docs prescribe for every optional variable —
    // a detached worktree is on no branch, so `branch` is unset there.
    repo.write_project_config(&format!(
        r#"pre-remove = "echo 'branch={{% if branch %}}{{{{ branch }}}}{{% endif %}}' > {branch_path}""#,
    ));
    repo.commit("Add config");

    // Pre-approve the command
    repo.write_test_config(r#"worktree-path = "../{{ repo }}.{{ branch }}""#);
    repo.write_test_approvals(&format!(
        r#"[projects."../origin"]
approved-commands = ["echo 'branch={{% if branch %}}{{{{ branch }}}}{{% endif %}}' > {branch_path}"]
"#,
    ));

    // Create a worktree and detach HEAD
    let worktree_path = repo.add_worktree("feature-branch-test");
    repo.detach_head_in_worktree("feature-branch-test");

    // Run wt remove (not a snapshot test - just verify behavior)
    let output = repo
        .wt_command()
        .args(["remove", "--foreground"])
        .current_dir(&worktree_path)
        .output()
        .expect("Failed to execute wt remove");

    assert!(
        output.status.success(),
        "wt remove should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify {{ branch }} is unset — not the literal "HEAD", which git would
    // resolve as a ref and which every guard written around `branch` passed
    // (issue #4009).
    let content =
        std::fs::read_to_string(&branch_file).expect("Hook should have created the branch file");
    assert_eq!(
        content.trim(),
        "branch=",
        "{{ branch }} should be unset for detached HEAD worktrees"
    );
}

///
/// When a worktree is created at a path that doesn't match the config template,
/// `wt remove` proceeds with no mismatch notice (the state is informational,
/// surfaced only by the `wt list` glyph).
#[rstest]
fn test_remove_path_mismatch(repo: TestRepo) {
    // Create a worktree at a non-standard path using raw git
    // (wt switch --create would put it at the expected path)
    let unexpected_path = repo
        .root_path()
        .parent()
        .unwrap()
        .join("weird-path-for-feature");

    repo.git_command()
        .args([
            "worktree",
            "add",
            unexpected_path.to_str().unwrap(),
            "-b",
            "feature",
        ])
        .run()
        .unwrap();

    // Remove the worktree - no mismatch notice
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "remove", &["feature"], None));
}

#[rstest]
fn test_remove_path_mismatch_foreground(repo: TestRepo) {
    // Create a worktree at a non-standard path using raw git
    let unexpected_path = repo
        .root_path()
        .parent()
        .unwrap()
        .join("another-weird-path");

    repo.git_command()
        .args([
            "worktree",
            "add",
            unexpected_path.to_str().unwrap(),
            "-b",
            "feature-fg",
        ])
        .run()
        .unwrap();

    // Remove in foreground mode - no mismatch notice
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--foreground", "feature-fg"],
        None
    ));
}

#[rstest]
fn test_remove_detached_worktree_in_multi(mut repo: TestRepo) {
    // Create two worktrees
    let _feature_a = repo.add_worktree("feature-a");
    let _feature_b = repo.add_worktree("feature-b");

    // Detach HEAD in feature-b
    repo.detach_head_in_worktree("feature-b");

    // From main, remove both. feature-a's worktree goes; feature-b was detached,
    // so its branch has no worktree and only the ref is deleted — with the
    // directory left behind named in the output rather than passed over (#3769).
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-a", "feature-b"],
        None
    ));
}

/// Reproduces #1661: "(detached)" is not a valid branch name — verify it fails.
#[rstest]
fn test_remove_detached_by_name_fails(mut repo: TestRepo) {
    repo.add_worktree("feature-detached");
    repo.detach_head_in_worktree("feature-detached");

    // "(detached)" is not a branch name — this should fail
    assert_cmd_snapshot!(make_snapshot_cmd(&repo, "remove", &["(detached)"], None));
}

/// Verify that detached worktrees can be removed by absolute path (#1661).
/// This ensures the CLI supports the same operation the picker uses.
#[rstest]
fn test_remove_detached_worktree_by_path(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-detached");
    repo.detach_head_in_worktree("feature-detached");

    assert!(worktree_path.exists());

    let worktree_str = worktree_path.to_string_lossy().to_string();
    let output = repo
        .wt_command()
        .args(["remove", &worktree_str, "--foreground", "--yes"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "wt remove should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !worktree_path.exists(),
        "Worktree directory should be removed"
    );
}

/// A detached worktree with `count` commits that are on no ref.
fn add_worktree_with_unreferenced_commits(repo: &mut TestRepo, count: usize) -> PathBuf {
    let path = repo.add_worktree("feature-detached");
    repo.detach_head_in_worktree("feature-detached");
    for n in 1..=count {
        std::fs::write(path.join(format!("work{n}.txt")), "work").unwrap();
        repo.run_git_in(&path, &["add", "."]);
        repo.run_git_in(&path, &["commit", "-m", &format!("detached work {n}")]);
    }
    path
}

/// Nothing but a detached worktree's own HEAD and reflog holds the commits made
/// in it, so removing it refuses while they are on no ref.
#[rstest]
#[case::one(1)]
#[case::several(2)]
fn test_remove_refuses_unreferenced_commits(mut repo: TestRepo, #[case] count: usize) {
    let path = add_worktree_with_unreferenced_commits(&mut repo, count);

    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_suffix(count.to_string());
    settings.bind(|| {
        assert_cmd_snapshot!(make_snapshot_cmd(
            &repo,
            "remove",
            &["../repo.feature-detached"],
            None
        ));
    });
    assert!(path.join("work1.txt").exists());

    // The hint's command puts them on a branch, and the removal goes ahead.
    repo.run_git_in(&path, &["branch", "rescued"]);
    let output = repo
        .wt_command()
        .args(["remove", "--foreground", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!path.exists());
}

/// Commits that a hook makes after the removal was planned count too.
#[rstest]
fn test_remove_refuses_commit_made_by_pre_remove_hook(mut repo: TestRepo) {
    let path = add_worktree_with_unreferenced_commits(&mut repo, 0);
    repo.write_test_config(
        r#"pre-remove = "echo work > hook.txt && git add hook.txt && git commit -m 'hook work'"
"#,
    );

    let output = repo
        .wt_command()
        .args(["remove", path.to_str().unwrap()])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("hook work"), "{stderr}");
    assert!(path.exists());
}

/// During a rebase git lists the branch being rebased, which doesn't hold the
/// commits made since. A rebase begun on a detached HEAD has no branch at all.
#[rstest]
#[case::on_branch(false)]
#[case::on_detached_head(true)]
fn test_remove_refuses_commits_made_during_a_rebase(mut repo: TestRepo, #[case] detached: bool) {
    let path = repo.add_worktree_with_commit("feature", "a.txt", "a", "feature work");
    if detached {
        repo.detach_head_in_worktree("feature");
    }
    let rebase = repo
        .git_command()
        .args(["rebase", "-i", "--force-rebase", "main"])
        .env("GIT_SEQUENCE_EDITOR", "sed -i.bak s/^pick/edit/")
        .current_dir(&path)
        .run()
        .unwrap();
    assert!(rebase.status.success(), "{rebase:?}");
    repo.commit_in_worktree(&path, "b.txt", "b", "made at the stop");
    let commit = repo.git_output(&["-C", path.to_str().unwrap(), "rev-parse", "HEAD"]);
    let remove = |args: &[&str]| {
        repo.wt_command()
            .args(["remove", path.to_str().unwrap(), "--no-delete-branch"])
            .args(args)
            .output()
            .unwrap()
    };

    let output = remove(&[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("made at the stop"), "{stderr}");
    assert!(path.exists());

    let output = remove(&["--force"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        repo.git_output(&["rev-parse", "refs/wt-backup/HEAD"]),
        commit
    );
}

/// A rebase or bisect begun on a detached HEAD moves HEAD off the commits it
/// began at. Independent-tip reduction ensures the hint names the top commit
/// (not the midpoint) and `--force` leaves `refs/wt-backup/HEAD` on it.
#[rstest]
#[case::rebase(&["rebase", "-i", "--force-rebase", "main"])]
#[case::bisect(&["bisect", "start", "HEAD", "HEAD~3"])]
fn test_remove_refuses_commits_an_operation_began_at(
    mut repo: TestRepo,
    #[case] operation: &[&str],
) {
    let path = add_worktree_with_unreferenced_commits(&mut repo, 3);
    let tip = repo.git_output(&["-C", path.to_str().unwrap(), "rev-parse", "HEAD"]);
    let short_tip = repo.git_output(&["rev-parse", "--short", &tip]);
    let started = repo
        .git_command()
        .args(operation.iter().copied())
        .env(
            "GIT_SEQUENCE_EDITOR",
            r#"f() { { echo break; cat "$1"; } > "$1.new" && mv "$1.new" "$1"; }; f"#,
        )
        .current_dir(&path)
        .run()
        .unwrap();
    assert!(started.status.success(), "{started:?}");
    let remove = |args: &[&str]| {
        repo.wt_command()
            .args(["remove", path.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap()
    };

    let output = remove(&[]);
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("detached work 3"), "{stderr}");
    assert!(
        stderr.contains(&format!("branch NAME {short_tip}")),
        "hint must name the top commit, not midpoint HEAD: {stderr}"
    );
    let force = remove(&["--force"]);
    assert!(force.status.success(), "{force:?}");
    assert_eq!(
        repo.git_output(&["rev-parse", "refs/wt-backup/HEAD"]),
        tip,
        "refs/wt-backup/HEAD must land on the top commit, not the midpoint"
    );
}

/// A bisect begun on a branch records only its name. Git won't delete a branch
/// that is being bisected, but `git update-ref` does. The bisect's own refs are
/// then all that hold its commits, and they go with the worktree.
#[rstest]
#[case::bad(&[])]
#[case::own_terms(&["--term-new=broken", "--term-old=works"])]
fn test_remove_refuses_commits_of_a_branch_deleted_during_a_bisect(
    mut repo: TestRepo,
    #[case] terms: &[&str],
) {
    let path = repo.add_worktree("feature");
    for i in 1..=4 {
        repo.commit_in_worktree(&path, "a.txt", &i.to_string(), &format!("feature work {i}"));
    }
    let tip = repo.git_output(&["rev-parse", "feature"]);
    repo.run_git_in(
        &path,
        &[&["bisect", "start"], terms, &["feature", "main"]].concat(),
    );
    repo.run_git(&["update-ref", "-d", "refs/heads/feature"]);
    let remove = |args: &[&str]| {
        repo.wt_command()
            .args(["remove", path.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap()
    };

    let output = remove(&[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("feature work 4"), "{stderr}");
    let force = remove(&["--force"]);
    assert!(force.status.success(), "{force:?}");
    assert_eq!(repo.git_output(&["rev-parse", "refs/wt-backup/HEAD"]), tip);
}

/// A stash holds its worktree's commits only until it is popped.
#[rstest]
fn test_remove_refuses_commits_held_by_a_stash(mut repo: TestRepo) {
    let path = add_worktree_with_unreferenced_commits(&mut repo, 1);
    std::fs::write(path.join("draft.txt"), "draft").unwrap();
    repo.run_git_in(&path, &["stash", "-u"]);

    let output = repo
        .wt_command()
        .args(["remove", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(path.exists());
}

/// A broken ref leaves unknown which commits are held, and a broken index what
/// has changed. `--force` still removes the worktree, and still keeps HEAD.
#[rstest]
#[case::ref_(false)]
#[case::index(true)]
fn test_remove_force_keeps_head_when_git_cannot_read(mut repo: TestRepo, #[case] index: bool) {
    let path = add_worktree_with_unreferenced_commits(&mut repo, 12);
    let git = |args: &[&str]| repo.git_output(&[&["-C", path.to_str().unwrap()], args].concat());
    let commit = git(&["rev-parse", "HEAD"]);
    if index {
        let index = git(&["rev-parse", "--absolute-git-dir"]) + "/index";
        std::fs::write(index, "broken").unwrap();
    } else {
        let output = repo
            .wt_command()
            .args(["remove", path.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&output.stderr).contains("… and 2 more"));
        let broken = repo.root_path().join(".git/refs/broken/ref");
        std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
        std::fs::write(broken, format!("{}\n", "1".repeat(40))).unwrap();
    }

    let output = repo
        .wt_command()
        .args(["remove", path.to_str().unwrap(), "--force"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(repo.root_path().join(".git/refs/wt-backup/HEAD"))
            .unwrap()
            .trim(),
        commit
    );
}

/// `--force` removes the worktree and keeps the commits under a backup ref.
/// When uncommitted changes are also present, a single backup commit on top of
/// HEAD retains both without writing `refs/wt-backup/HEAD` twice.
#[rstest]
#[case::clean(false)]
#[case::dirty(true)]
fn test_remove_force_backs_up_unreferenced_commits(mut repo: TestRepo, #[case] dirty: bool) {
    let path = add_worktree_with_unreferenced_commits(&mut repo, 1);
    let commit = repo.git_output(&["-C", path.to_str().unwrap(), "rev-parse", "HEAD"]);
    repo.run_git(&["update-ref", "refs/wt-backup/HEAD", &commit]);
    let remove = |args: &[&str]| {
        repo.wt_command()
            .args(["remove", path.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap()
    };

    assert_eq!(remove(&[]).status.code(), Some(2));
    repo.run_git(&["update-ref", "-d", "refs/wt-backup/HEAD"]);

    if dirty {
        std::fs::write(path.join("wip.txt"), "wip").unwrap();
    }
    let output = remove(&["--force"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let reflog_entries = repo.git_output(&["reflog", "show", "--format=%H", "refs/wt-backup/HEAD"]);
    assert_eq!(
        reflog_entries.lines().count(),
        1,
        "refs/wt-backup/HEAD should be written once: {reflog_entries}"
    );
    if dirty {
        assert_eq!(
            repo.git_output(&["rev-parse", "refs/wt-backup/HEAD^"]),
            commit
        );
    } else {
        assert!(stderr.contains("on no branch or tag"), "{stderr}");
        assert_eq!(
            repo.git_output(&["rev-parse", "refs/wt-backup/HEAD"]),
            commit
        );
    }
}

/// Removing a dirty detached worktree mid-rebase (`--force`) backs up the
/// pre-rebase `orig-head` and the dirty snapshot onto distinct `refs/wt-backup/`
/// refs so neither overwrites the other and every printed hint stays accurate.
#[rstest]
fn test_remove_force_conflicted_rebase_keeps_distinct_backup_refs(mut repo: TestRepo) {
    // Advance main with a conflicting edit to shared.txt
    fs::write(repo.root_path().join("shared.txt"), "base\n").unwrap();
    repo.run_git(&["add", "shared.txt"]);
    repo.run_git(&["commit", "-m", "add shared.txt"]);

    let path = repo.add_worktree("rebase-wt");
    repo.run_git_in(&path, &["checkout", "--detach"]);
    fs::write(path.join("shared.txt"), "side change\n").unwrap();
    repo.run_git_in(&path, &["add", "shared.txt"]);
    repo.run_git_in(&path, &["commit", "-m", "side commit"]);
    let orig_head = repo.git_output(&["-C", path.to_str().unwrap(), "rev-parse", "HEAD"]);
    let short_orig = repo.git_output(&["rev-parse", "--short", &orig_head]);

    // Conflicting commit on main, then start a rebase in the detached worktree.
    fs::write(repo.root_path().join("shared.txt"), "main change\n").unwrap();
    repo.run_git(&["add", "shared.txt"]);
    repo.run_git(&["commit", "-m", "main commit"]);
    let rebase = repo
        .git_command()
        .current_dir(&path)
        .args(["rebase", "main"])
        .run()
        .unwrap();
    assert!(!rebase.status.success(), "expected rebase conflict");

    let output = repo
        .wt_command()
        .args(["remove", "--force", "--foreground", path.to_str().unwrap()])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "{stderr}");

    let extra_ref = format!("refs/wt-backup/HEAD-{short_orig}");
    assert_eq!(repo.git_output(&["rev-parse", &extra_ref]), orig_head);
    assert!(
        stderr.contains(&format!("Backup created @ {extra_ref} ({short_orig})")),
        "expected distinct backup ref hint for orig-head: {stderr}"
    );
    assert!(
        stderr.contains("Backup created @ refs/wt-backup/HEAD ("),
        "expected dirty snapshot hint on refs/wt-backup/HEAD: {stderr}"
    );
    let dirty_backup = repo.git_output(&["rev-parse", "refs/wt-backup/HEAD"]);
    assert_ne!(dirty_backup, orig_head);
}

/// Commits whose content the default branch already has are as safe to lose as
/// an integrated branch's.
#[rstest]
fn test_remove_detached_worktree_after_squash_merge(mut repo: TestRepo) {
    let path = add_worktree_with_unreferenced_commits(&mut repo, 2);
    let head = repo.git_output(&["-C", path.to_str().unwrap(), "rev-parse", "HEAD"]);
    repo.run_git(&["merge", "--squash", &head]);
    repo.run_git(&["commit", "-m", "squashed"]);

    let output = repo
        .wt_command()
        .args(["remove", "--foreground", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!path.exists());
}

/// Verify that detached worktrees can be removed by relative path.
/// This tests `Repository::resolve_worktree`'s path resolution, which here runs
/// from a cwd inside the repo.
#[rstest]
fn test_remove_detached_worktree_by_relative_path(mut repo: TestRepo) {
    repo.add_worktree("feature-detached");
    repo.detach_head_in_worktree("feature-detached");

    // From the main worktree (repo/), the detached worktree is at ../repo.feature-detached
    let relative_path = "../repo.feature-detached";
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &[relative_path, "--foreground", "--yes"],
        None,
    ));
}

/// A relative path resolves against `-C`, not the process cwd — git's own rule
/// for path arguments under `-C`.
///
/// The test above reaches the worktree from a cwd inside the repo, the route
/// that works under either rule. Running from outside the repo is what tells
/// the two resolution bases apart: `../repo.feature-detached` names the
/// worktree only when it is resolved from the `-C` directory.
#[rstest]
fn test_remove_detached_worktree_by_relative_path_honors_directory_flag(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-detached");
    repo.detach_head_in_worktree("feature-detached");

    let outside = repo.root_path().parent().unwrap().to_path_buf();
    let root = repo.root_path().to_string_lossy().to_string();
    let output = repo
        .wt_command()
        .current_dir(&outside)
        .args([
            "-C",
            &root,
            "remove",
            "../repo.feature-detached",
            "--foreground",
            "--yes",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "remove should resolve the relative path against -C:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !worktree_path.exists(),
        "the worktree the path names relative to -C should be gone"
    );
}

/// Test that resolve_worktree("@") works when the worktree is accessed via a symlink.
///
/// This tests the path normalization fix where:
/// - `root()` returns a canonicalized path (symlinks resolved)
/// - `wt.path` from git is the raw path (symlinks not resolved)
///
/// Without proper canonicalization, comparison fails on systems with symlinks
/// (e.g., macOS /var -> /private/var).
#[cfg(unix)]
#[rstest]
fn test_remove_at_symbol_via_symlink(mut repo: TestRepo) {
    use std::os::unix::fs::symlink;

    let worktree_path = repo.add_worktree("feature-symlink");

    // Create a symlink pointing to the worktree
    let symlink_path = repo
        .root_path()
        .parent()
        .unwrap()
        .join("symlink-to-feature");
    symlink(&worktree_path, &symlink_path).expect("Failed to create symlink");

    // Verify symlink was created
    assert!(
        symlink_path.is_symlink(),
        "Symlink should exist at {:?}",
        symlink_path
    );

    // Run `wt remove @` from the symlinked path
    // This tests that resolve_worktree("@") properly handles symlinked paths
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["@"],
        Some(&symlink_path)
    ));
}

// ============================================================================
// Pruned Worktree Tests
// ============================================================================

/// When a worktree's directory is deleted externally (e.g., `rm -rf`), the git
/// metadata becomes stale. `wt remove` should prune this stale metadata and
/// proceed with branch deletion, rather than erroring.
///
/// This makes `wt remove` more idempotent - it puts the repository into the
/// correct end state regardless of whether the directory exists.
#[rstest]
fn test_remove_pruned_worktree_directory_missing(mut repo: TestRepo) {
    // Create a worktree
    let worktree_path = repo.add_worktree("feature-pruned");

    // Verify the worktree exists
    assert!(worktree_path.exists(), "Worktree should exist initially");

    // Externally delete the worktree directory (simulating user running `rm -rf`)
    std::fs::remove_dir_all(&worktree_path).expect("Failed to remove worktree directory");
    assert!(
        !worktree_path.exists(),
        "Worktree directory should be deleted"
    );

    // Verify git still thinks the worktree exists (stale metadata)
    let list_output = repo
        .git_command()
        .args(["worktree", "list", "--porcelain"])
        .run()
        .unwrap();
    let list_str = String::from_utf8_lossy(&list_output.stdout);
    assert!(
        list_str.contains("feature-pruned"),
        "Git should still list the stale worktree"
    );

    // `wt remove feature-pruned` should prune the stale metadata and delete the branch
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-pruned"],
        None
    ));

    // Verify the stale worktree metadata is cleaned up
    let list_after = repo
        .git_command()
        .args(["worktree", "list", "--porcelain"])
        .run()
        .unwrap();
    let list_after_str = String::from_utf8_lossy(&list_after.stdout);
    assert!(
        !list_after_str.contains("feature-pruned"),
        "Stale worktree should be pruned"
    );

    // Verify the branch is deleted
    let branch_exists = repo
        .git_command()
        .args(["branch", "--list", "feature-pruned"])
        .run()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&branch_exists.stdout)
            .trim()
            .is_empty(),
        "Branch should be deleted"
    );
}

/// Test pruning with --no-delete-branch: should prune metadata but keep the branch
#[rstest]
fn test_remove_pruned_worktree_keep_branch(mut repo: TestRepo) {
    // Create a worktree
    let worktree_path = repo.add_worktree("feature-pruned-keep");

    // Delete the worktree directory externally
    std::fs::remove_dir_all(&worktree_path).expect("Failed to remove worktree directory");

    // Remove with --no-delete-branch
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["--no-delete-branch", "feature-pruned-keep"],
        None
    ));

    // Verify the branch still exists
    let branch_exists = repo
        .git_command()
        .args(["branch", "--list", "feature-pruned-keep"])
        .run()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&branch_exists.stdout)
            .trim()
            .is_empty(),
        "Branch should still exist"
    );
}

/// Test pruning a stale worktree with an unmerged branch: should prune metadata,
/// retain branch, and show hint to force-delete
#[rstest]
fn test_remove_pruned_worktree_unmerged_branch(mut repo: TestRepo) {
    // Create a worktree with a real change (unmerged with main)
    let worktree_path = repo.add_worktree("feature-pruned-unmerged");
    std::fs::write(worktree_path.join("unmerged.txt"), "unmerged work\n").unwrap();
    repo.git_command()
        .args(["add", "unmerged.txt"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();
    repo.git_command()
        .args(["commit", "-m", "unmerged work"])
        .current_dir(&worktree_path)
        .run()
        .unwrap();

    // Delete the worktree directory externally (simulating user running `rm -rf`)
    std::fs::remove_dir_all(&worktree_path).expect("Failed to remove worktree directory");

    // Remove: should prune stale metadata but retain the unmerged branch
    assert_cmd_snapshot!(make_snapshot_cmd(
        &repo,
        "remove",
        &["feature-pruned-unmerged"],
        None
    ));

    // Verify the branch still exists (retained because unmerged)
    let branch_exists = repo
        .git_command()
        .args(["branch", "--list", "feature-pruned-unmerged"])
        .run()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&branch_exists.stdout)
            .trim()
            .is_empty(),
        "Unmerged branch should be retained"
    );
}

// ============================================================================
// Instant Removal Tests (move-then-delete optimization)
// ============================================================================

/// Background removal should make the original worktree path unavailable immediately.
///
/// This tests the move-then-delete optimization: the worktree directory is renamed
/// to a staging path synchronously, so the original path is gone before wt returns.
/// The actual deletion (rm -rf) happens in the background.
#[rstest]
fn test_remove_background_path_gone_immediately(mut repo: TestRepo) {
    // Create a worktree
    let worktree_path = repo.add_worktree("feature-instant");

    // Verify the worktree exists
    assert!(worktree_path.exists(), "Worktree should exist initially");

    // Remove in background mode (default) - NOT using snapshot since we need to check state after
    let output = repo
        .wt_command()
        .args(["remove", "feature-instant"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "wt remove should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The worktree contents should be gone IMMEDIATELY (moved to .git/wt/trash/).
    // No placeholder created because this is a non-current worktree removal.
    assert!(!worktree_path.exists(), "Worktree should be fully removed");
}

/// Background removal should prune git worktree metadata synchronously.
///
/// After removal, `git worktree list` should NOT show the removed worktree,
/// even before the background rm -rf completes.
#[rstest]
fn test_remove_background_git_metadata_pruned(mut repo: TestRepo) {
    // Create a worktree
    let _worktree_path = repo.add_worktree("feature-prune-test");

    // Verify git knows about the worktree
    let list_before = repo
        .git_command()
        .args(["worktree", "list", "--porcelain"])
        .run()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&list_before.stdout).contains("feature-prune-test"),
        "Git should list the worktree before removal"
    );

    // Remove in background mode
    let output = repo
        .wt_command()
        .args(["remove", "feature-prune-test"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "wt remove should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Git worktree metadata should be pruned IMMEDIATELY
    let list_after = repo
        .git_command()
        .args(["worktree", "list", "--porcelain"])
        .run()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&list_after.stdout).contains("feature-prune-test"),
        "Git should NOT list the worktree after removal (metadata should be pruned)"
    );
}

/// Background removal should delete the branch synchronously when it's merged.
///
/// On the fast path (rename-then-prune), the branch is deleted synchronously
/// after pruning git metadata, before the background `rm -rf` runs.
/// This prevents races where the user creates a new worktree with the same
/// branch name before the background process completes.
#[rstest]
fn test_remove_background_deletes_merged_branch(mut repo: TestRepo) {
    // Create a worktree with the branch already merged to main (same commit)
    let _worktree_path = repo.add_worktree("feature-merged");

    // Verify branch exists before removal
    let branches_before = repo
        .git_command()
        .args(["branch", "--list", "feature-merged"])
        .run()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&branches_before.stdout)
            .trim()
            .is_empty(),
        "Branch should exist before removal"
    );

    // Remove in background mode (default)
    let output = repo
        .wt_command()
        .args(["remove", "feature-merged"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "wt remove should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Branch should be deleted IMMEDIATELY (synchronously, not in background)
    let branches_after = repo
        .git_command()
        .args(["branch", "--list", "feature-merged"])
        .run()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&branches_after.stdout)
            .trim()
            .is_empty(),
        "Branch should be deleted synchronously after wt remove returns"
    );
}

/// Test that worktree paths containing special characters are handled correctly.
///
/// This tests that the `rm -rf -- <path>` command correctly handles paths
/// that might be misinterpreted as options.
#[rstest]
fn test_remove_worktree_with_special_path_chars(mut repo: TestRepo) {
    // Create a worktree with special characters in the branch name
    // (which becomes part of the path)
    let _worktree_path = repo.add_worktree("feature--double-dash");

    // Verify worktree exists
    let list_before = repo
        .git_command()
        .args(["worktree", "list", "--porcelain"])
        .run()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&list_before.stdout).contains("feature--double-dash"),
        "Worktree should exist before removal"
    );

    // Remove the worktree
    let output = repo
        .wt_command()
        .args(["remove", "feature--double-dash"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "wt remove should succeed for path with special chars: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Poll for background worktree removal
    crate::common::wait_for("worktree with special chars removed", || {
        let list = repo
            .git_command()
            .args(["worktree", "list", "--porcelain"])
            .run()
            .unwrap();
        !String::from_utf8_lossy(&list.stdout).contains("feature--double-dash")
    });
}

/// Test that background removal falls back to legacy git worktree remove
/// when the instant rename fails.
///
/// This tests the fallback path: when std::fs::rename() fails (e.g., cross-filesystem,
/// permissions, or in this case a blocking file), we fall back to the legacy
/// `git worktree remove` command which handles cleanup properly.
#[rstest]
fn test_remove_background_fallback_on_rename_failure(mut repo: TestRepo) {
    // Create a worktree
    let worktree_path = repo.add_worktree("feature-fallback");

    // Calculate the expected staged path that the rename would use.
    // The path is: <git-common-dir>/wt/trash/<name>-<TEST_EPOCH>
    // Since WT_TEST_EPOCH is set by the test harness, the timestamp is deterministic.
    let git_common_dir = crate::common::resolve_git_common_dir(repo.root_path());
    let trash_dir = git_common_dir.join("wt/trash");
    std::fs::create_dir_all(&trash_dir).unwrap();
    let staged_path = trash_dir.join(format!(
        "{}-{}",
        worktree_path.file_name().unwrap().to_string_lossy(),
        crate::common::TEST_EPOCH
    ));

    // Create a regular file at the staged path to block the rename.
    // On POSIX systems, you cannot rename a directory to an existing file.
    std::fs::write(&staged_path, "blocking file").unwrap();

    // Verify worktree exists before removal
    assert!(
        worktree_path.exists(),
        "Worktree should exist before removal"
    );

    // Remove in background mode - should fall back to legacy removal
    let output = repo
        .wt_command()
        .args(["remove", "feature-fallback"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "wt remove should succeed even when instant rename fails: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Poll for the legacy background `git worktree remove`
    crate::common::wait_for("worktree removed by legacy fallback", || {
        !worktree_path.exists()
    });

    // Poll for branch deletion (happens after worktree removal in background command)
    crate::common::wait_for("branch deleted by legacy fallback", || {
        let branches = repo
            .git_command()
            .args(["branch", "--list", "feature-fallback"])
            .run()
            .unwrap();
        String::from_utf8_lossy(&branches.stdout).trim().is_empty()
    });

    // Clean up the blocking file
    let _ = std::fs::remove_file(&staged_path);
}

/// Block the rename-into-trash fast path for `worktree_path` by pre-creating a
/// regular file at its deterministic staged path. Returns that path so the
/// caller can clean it up. (On POSIX a directory cannot be renamed onto an
/// existing file, so `stage_worktree_removal` falls back to legacy removal.)
fn block_staged_rename(repo: &TestRepo, worktree_path: &std::path::Path) -> std::path::PathBuf {
    let trash_dir = crate::common::resolve_git_common_dir(repo.root_path()).join("wt/trash");
    std::fs::create_dir_all(&trash_dir).unwrap();
    let git_dir = repo
        .git_command()
        .args(["rev-parse", "--absolute-git-dir"])
        .current_dir(worktree_path)
        .run()
        .unwrap();
    assert!(git_dir.status.success(), "{git_dir:?}");
    let path = std::str::from_utf8(git_dir.stdout.strip_suffix(b"\n").unwrap()).unwrap();
    let mut staged_name = Path::new(path).file_name().unwrap().to_os_string();
    staged_name.push(format!("-{}", crate::common::TEST_EPOCH));
    let staged_path = trash_dir.join(staged_name);
    std::fs::write(&staged_path, "blocking file").unwrap();
    staged_path
}

/// The rename-failure fallback honors `-D`: an unmerged branch is force-deleted
/// by the Rust child after `git worktree remove` succeeds.
#[rstest]
fn test_remove_background_fallback_force_delete_branch(mut repo: TestRepo) {
    repo.commit("initial");
    // Unmerged branch: a plain `-d` would refuse it, so this exercises the
    // `BranchDeletionMode::ForceDelete` arm of the fallback command builder.
    let worktree_path =
        repo.add_worktree_with_commit("feature-force", "f.txt", "content", "unmerged commit");
    let staged_path = block_staged_rename(&repo, &worktree_path);

    let output = repo
        .wt_command()
        .args(["remove", "--force", "-D", "feature-force"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt remove --force -D should succeed via the legacy fallback: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    crate::common::wait_for("worktree removed by legacy fallback", || {
        !worktree_path.exists()
    });
    crate::common::wait_for("unmerged branch force-deleted by legacy fallback", || {
        let branches = repo
            .git_command()
            .args(["branch", "--list", "feature-force"])
            .run()
            .unwrap();
        String::from_utf8_lossy(&branches.stdout).trim().is_empty()
    });

    let _ = std::fs::remove_file(&staged_path);
}

/// The force-delete fallback must pass a flag-like branch after `--`. Git
/// accepts such refs through plumbing, even though its branch parser cannot
/// create or delete them without an option separator.
#[rstest]
fn test_remove_background_fallback_force_deletes_flag_like_branch(mut repo: TestRepo) {
    repo.commit("initial");
    let worktree_path = repo.add_worktree("flag-like-holder");
    repo.run_git(&["update-ref", "refs/heads/-x", "HEAD"]);
    repo.run_git_in(&worktree_path, &["symbolic-ref", "HEAD", "refs/heads/-x"]);
    repo.run_git(&["branch", "-D", "flag-like-holder"]);
    let staged_path = block_staged_rename(&repo, &worktree_path);

    let output = repo
        .wt_command()
        .args(["remove", "--force", "-D", worktree_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt remove --force -D should start the legacy fallback: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    crate::common::wait_for("flag-like worktree removed by legacy fallback", || {
        !worktree_path.exists()
    });
    crate::common::wait_for("flag-like branch force-deleted by legacy fallback", || {
        !repo
            .git_command()
            .args(["show-ref", "--verify", "--quiet", "refs/heads/-x"])
            .run()
            .unwrap()
            .status
            .success()
    });

    let _ = std::fs::remove_file(&staged_path);
}

/// The rename-failure fallback removes a detached-HEAD worktree with no branch
/// to delete — the `_` arm of the fallback command builder. `wt remove` resolves
/// the detached worktree by path.
#[rstest]
fn test_remove_background_fallback_detached_worktree(mut repo: TestRepo) {
    repo.commit("initial");
    let worktree_path = repo.add_worktree("feature-detached");
    repo.detach_head_in_worktree("feature-detached");
    let staged_path = block_staged_rename(&repo, &worktree_path);

    let output = repo
        .wt_command()
        .args(["remove", worktree_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt remove of a detached worktree should succeed via the legacy fallback: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    crate::common::wait_for("detached worktree removed by legacy fallback", || {
        !worktree_path.exists()
    });

    let _ = std::fs::remove_file(&staged_path);
}

/// `wt remove` deletes entries an interrupted removal left in `.git/wt/trash/`.
///
/// Each staged removal and each trash sweep starts a detached
/// `wt _drain-trash`, which deletes every staged entry, including read-only
/// directories that `rm -rf` can't delete. Entries not named
/// `<name>-<timestamp>` were not staged by worktrunk and stay.
#[rstest]
fn test_remove_drains_leftover_trash_entries(mut repo: TestRepo) {
    let git_common_dir = crate::common::resolve_git_common_dir(repo.root_path());
    let trash_dir = git_common_dir.join("wt/trash");
    std::fs::create_dir_all(&trash_dir).unwrap();

    let day = 24 * 60 * 60;
    let stale_entry = trash_dir.join(format!(
        "orphan-stale-{}",
        crate::common::TEST_EPOCH - 2 * day
    ));
    let fresh_entry = trash_dir.join(format!("orphan-fresh-{}", crate::common::TEST_EPOCH));
    let foreign_entry = trash_dir.join("not-staged");
    for entry in [&stale_entry, &fresh_entry, &foreign_entry] {
        std::fs::create_dir(entry).unwrap();
        std::fs::write(entry.join("marker"), "leftover").unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stale_entry, std::fs::Permissions::from_mode(0o555)).unwrap();
    }

    // Create and remove a real worktree to trigger the drain.
    let _ = repo.add_worktree("feature-sweep");
    let output = repo
        .wt_command()
        .args(["remove", "feature-sweep"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt remove should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    crate::common::wait_for("leftover trash entries drained", || {
        !stale_entry.exists() && !fresh_entry.exists()
    });
    assert!(
        foreign_entry.exists(),
        "unstaged entries must be left alone"
    );
}

/// While another drain holds `trash.lock`, a removal leaves its staged entry
/// to that drain; the next removal after the lock frees deletes it.
#[rstest]
fn test_remove_leaves_entries_to_the_running_drain(mut repo: TestRepo) {
    let git_common_dir = crate::common::resolve_git_common_dir(repo.root_path());
    let trash_dir = git_common_dir.join("wt/trash");
    std::fs::create_dir_all(&trash_dir).unwrap();
    let holder = std::fs::File::create(git_common_dir.join("wt/trash.lock")).unwrap();
    holder.lock().unwrap();

    let _ = repo.add_worktree("feature-held");
    let output = repo
        .wt_command()
        .args(["remove", "feature-held"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let staged: Vec<_> = std::fs::read_dir(&trash_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(staged.len(), 1, "the lock holder owns the deletion");

    drop(holder);
    let _ = repo.add_worktree("feature-next");
    let output = repo
        .wt_command()
        .args(["remove", "feature-next"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    crate::common::wait_for("trash drained after the lock frees", || {
        std::fs::read_dir(&trash_dir).unwrap().next().is_none()
    });
}

/// `wt _drain-trash` drains only the trash of the repository at its cwd, the
/// way the post-removal sweep runs it from `.git/wt`. Outside a repository it
/// fails and deletes nothing, however the directory's entries are named.
#[rstest]
fn test_drain_trash_derives_the_trash_from_the_repository(repo: TestRepo) {
    let outside = worktrunk::testing::tempdir().unwrap();
    let lookalike = outside.path().join("backup-2024");
    fs::create_dir(&lookalike).unwrap();
    let output = repo
        .wt_command()
        .arg("_drain-trash")
        .current_dir(outside.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(lookalike.exists());

    let wt_dir = crate::common::resolve_git_common_dir(repo.root_path()).join("wt");
    let staged = wt_dir.join("trash/feature-1700000000");
    fs::create_dir_all(&staged).unwrap();
    let output = repo
        .wt_command()
        .arg("_drain-trash")
        .current_dir(&wt_dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!staged.exists());

    // A repository deleted before its drain starts took the trash with it.
    let output = repo
        .wt_command()
        .arg("-C")
        .arg(outside.path().join("deleted/.git"))
        .arg("_drain-trash")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

/// Run as a `!wt` alias, `wt remove` inherits a `GIT_DIR` naming the invoking
/// worktree's gitdir, which the removal prunes. The detached drain discovers
/// the repository from its cwd instead, so it still empties the trash.
#[rstest]
fn test_remove_drains_trash_under_inherited_git_dir(mut repo: TestRepo) {
    let feature_wt = repo.add_worktree("feature");
    let git_dir = fs::read_to_string(feature_wt.join(".git")).unwrap();
    let git_dir = PathBuf::from(git_dir.trim().strip_prefix("gitdir: ").unwrap());

    let output = repo
        .wt_command()
        .current_dir(&feature_wt)
        .args(["remove", "--no-delete-branch", "--yes"])
        .env("GIT_DIR", &git_dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!git_dir.exists());

    let trash_dir = crate::common::resolve_git_common_dir(repo.root_path()).join("wt/trash");
    crate::common::wait_for("trash drained", || {
        fs::read_dir(&trash_dir).unwrap().next().is_none()
    });
}

/// `wt remove` stops the removed worktree's fsmonitor daemon with that
/// worktree as cwd, so the stop must not forward an inherited `GIT_DIR`. A
/// `!wt` alias from linked worktree `l1` exports `GIT_DIR` as `l1`'s private
/// gitdir, and `git fsmonitor--daemon stop` run in `l2` with that `GIT_DIR`
/// stops `l1`'s daemon and leaves `l2`'s running.
///
/// A `git` shim on `PATH` records the `GIT_DIR` the stop receives and exits
/// without contacting a daemon.
#[rstest]
#[cfg(unix)]
fn test_remove_fsmonitor_stop_drops_inherited_git_dir(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let l1 = repo.add_worktree("l1");
    let l2 = repo.add_worktree("l2");
    let l1_git_dir = fs::read_to_string(l1.join(".git")).unwrap();
    let l1_git_dir = l1_git_dir.trim().strip_prefix("gitdir: ").unwrap();

    let scratch = crate::common::test_tempdir();
    let marker = scratch.path().join("stop-git-dir");
    let bin_dir = scratch.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    let shim = bin_dir.join("git");
    fs::write(
        &shim,
        format!(
            r#"#!/bin/sh
if [ "$1 $2" = 'fsmonitor--daemon stop' ]; then
  printf '%s' "$GIT_DIR" > {marker}
  exit 0
fi
exec {real_git} "$@"
"#,
            marker = shell_escape::unix::escape(marker.to_string_lossy()),
            real_git = shell_escape::unix::escape(which::which("git").unwrap().to_string_lossy()),
        ),
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cmd = repo.wt_command();
    crate::common::prepend_path(&mut cmd, &bin_dir);
    let output = cmd
        .current_dir(&l1)
        .args(["remove", "l2"])
        .env("GIT_DIR", l1_git_dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wt remove failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let seen = fs::read_to_string(&marker)
        .unwrap_or_else(|e| panic!("no fsmonitor daemon stop ran for {}: {e}", l2.display()));
    assert_eq!(
        seen,
        "",
        "fsmonitor daemon stop in {} inherited GIT_DIR",
        l2.display()
    );
}

/// Tests that foreground removal shows remaining directory entries when
/// `git worktree remove` fails because a directory can't be deleted.
///
/// Uses Unix permissions (non-writable directory) to prevent deletion of
/// a gitignored directory with a non-writable subdirectory. The fast path
/// (rename to trash) handles this gracefully — the entire worktree directory
/// is renamed atomically regardless of internal permissions.
#[rstest]
#[cfg(unix)]
fn test_remove_foreground_succeeds_with_stuck_directory(mut repo: TestRepo) {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let worktree_path = repo.add_worktree("feature-stuck");

    // Add .gitignore so the stuck directory passes the clean check
    fs::write(worktree_path.join(".gitignore"), "stuck/\n").unwrap();
    repo.run_git_in(&worktree_path, &["add", ".gitignore"]);
    repo.run_git_in(&worktree_path, &["commit", "-m", "Add gitignore"]);

    // Create gitignored directory with a non-writable file inside. Root ignores
    // the mode, so there the directory is removable like any other and the
    // test checks only the common outcome.
    let stuck_dir = worktree_path.join("stuck");
    fs::create_dir_all(&stuck_dir).unwrap();
    fs::write(stuck_dir.join("file.txt"), "content").unwrap();
    fs::set_permissions(&stuck_dir, Permissions::from_mode(0o555)).unwrap();

    let output = repo
        .wt_command()
        .args(["remove", "--foreground", "feature-stuck"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "Remove should succeed via fast path, got: {stderr}"
    );
    assert!(!worktree_path.exists(), "Worktree directory should be gone");
    let trash_dir = repo.root_path().join(".git/wt/trash");
    assert!(
        fs::read_dir(&trash_dir).unwrap().next().is_none(),
        "the read-only directory should be deleted with the rest of the worktree"
    );
}

/// Same as above but for the detached HEAD code path.
#[rstest]
#[cfg(unix)]
fn test_remove_foreground_succeeds_with_stuck_directory_detached(mut repo: TestRepo) {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let worktree_path = repo.add_worktree("feature-stuck-detached");

    // Commit .gitignore, then detach HEAD
    fs::write(worktree_path.join(".gitignore"), "stuck/\n").unwrap();
    repo.run_git_in(&worktree_path, &["add", ".gitignore"]);
    repo.run_git_in(&worktree_path, &["commit", "-m", "Add gitignore"]);
    repo.detach_head_in_worktree("feature-stuck-detached");

    // Create gitignored directory with a non-writable file inside
    let stuck_dir = worktree_path.join("stuck");
    fs::create_dir_all(&stuck_dir).unwrap();
    fs::write(stuck_dir.join("file.txt"), "content").unwrap();
    fs::set_permissions(&stuck_dir, Permissions::from_mode(0o555)).unwrap();

    let output = repo
        .wt_command()
        .args(["remove", "--foreground"])
        .current_dir(&worktree_path)
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "Remove should succeed via fast path, got: {stderr}"
    );
    assert!(!worktree_path.exists(), "Worktree directory should be gone");
    let trash_dir = repo.root_path().join(".git/wt/trash");
    assert!(
        fs::read_dir(&trash_dir).unwrap().next().is_none(),
        "the read-only directory should be deleted with the rest of the worktree"
    );
}

/// Worktrees with initialized git submodules should be removable.
///
/// Git refuses `git worktree remove` when submodules are initialized,
/// requiring `--force`. This test verifies that `wt remove --foreground`
/// handles this automatically (retries with `--force`).
///
/// Regression test for <https://github.com/max-sixty/worktrunk/issues/1194>.
#[rstest]
fn test_remove_foreground_with_submodules(mut repo: TestRepo) {
    let worktree_path = add_worktree_with_submodule(&mut repo, "feature-submod");

    // Remove the worktree in foreground mode — should succeed despite submodules
    let output = repo
        .wt_command()
        .args(["remove", "--foreground", "feature-submod"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "Remove should succeed with submodules, got: {stderr}"
    );
    assert!(
        !worktree_path.exists(),
        "Worktree directory should be removed"
    );
    // The submodule's only commit is on its remote.
    assert!(!stderr.contains("has commits on no remote"), "{stderr}");
}

/// A gitlink with no `.gitmodules` entry, left by committing a nested clone,
/// fails `git submodule status`. Every worktree of that repository checks it
/// out as an empty directory with nothing to lose, so removal goes ahead. One
/// that holds a repository with its own commit refuses, and so does one that
/// holds a file (even with `GIT_LITERAL_PATHSPECS=1`), which `git status` never shows.
#[rstest]
#[case::empty("")]
#[case::holds_a_commit("commit")]
#[case::holds_a_file("file")]
fn test_remove_with_unmapped_gitlink(
    mut repo: TestRepo,
    #[case] holds: &str,
    #[values(false, true)] through_git: bool,
) {
    if through_git {
        // A file where the trash directory goes makes removal fall back to git.
        fs::create_dir_all(repo.root_path().join(".git/wt")).unwrap();
        fs::write(repo.root_path().join(".git/wt/trash"), "").unwrap();
    }
    let head = repo.git_output(&["rev-parse", "HEAD"]);
    let entry = format!("160000,{head},stray");
    repo.run_git(&["update-index", "--add", "--cacheinfo", &entry]);
    std::fs::create_dir_all(repo.root_path().join("stray")).unwrap();
    repo.run_git(&["commit", "-m", "Commit a nested clone by mistake"]);
    let worktree_path = repo.add_worktree("feature-stray");
    let stray = worktree_path.join("stray");
    if holds == "file" {
        std::fs::write(stray.join("notes.txt"), "only copy").unwrap();
    } else if holds == "commit" {
        let source = repo.root_path().to_str().unwrap();
        repo.run_git_in(&worktree_path, &["clone", "--quiet", source, "stray"]);
        repo.run_git_in(&stray, &["commit", "--allow-empty", "-m", "Only here"]);
        repo.run_git_in(&worktree_path, &["commit", "-am", "Pin it"]);
    }

    let mut cmd = repo.wt_command();
    if holds == "file" {
        cmd.env("GIT_LITERAL_PATHSPECS", "1");
    }
    let output = cmd
        .args(["remove", "--foreground", "feature-stray"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.success(), holds.is_empty(), "{stderr}");
    assert_eq!(worktree_path.exists(), !holds.is_empty(), "{stderr}");
}

/// Background fallback (`rename_into_trash` unavailable) still removes a clean
/// worktree with initialized submodules by synthesizing `--force` for
/// `git worktree remove`.
#[rstest]
fn test_remove_background_fallback_succeeds_with_initialized_submodule(mut repo: TestRepo) {
    fs::create_dir_all(repo.root_path().join(".git/wt")).unwrap();
    fs::write(repo.root_path().join(".git/wt/trash"), "").unwrap();
    let worktree_path = add_worktree_with_submodule(&mut repo, "feature-submod-bg-fallback");

    let output = repo
        .wt_command()
        .args(["remove", "feature-submod-bg-fallback"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    crate::common::wait_for_worktree_removed(&worktree_path);
}

/// A submodule commit reachable from no remote-tracking ref lives only in the
/// worktree's module store, so removal warns before deleting it, and still
/// removes: shallow or SHA-fetched pins can look the same. `--force` warns too,
/// since no backup holds the commit.
#[rstest]
fn test_remove_warns_about_local_submodule_commits(
    mut repo: TestRepo,
    #[values(false, true)] force: bool,
) {
    let worktree_path = add_worktree_with_submodule(&mut repo, "feature-submod-local");
    let submodule = worktree_path.join("submod");
    repo.run_git_in(&submodule, &["commit", "--allow-empty", "-m", "local only"]);
    // Record the new pin, so the worktree itself is clean.
    repo.run_git_in(&worktree_path, &["commit", "-am", "bump submod"]);

    let output = repo
        .wt_command()
        .args(["remove", "--foreground", "feature-submod-local"])
        .args(force.then_some("--force"))
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains(
            "Submodule submod has commits on no remote; removing the worktree deletes them"
        ),
        "{stderr}"
    );
    assert!(!worktree_path.exists());
}

/// The `--force` backup holds a submodule only as its checked-out commit's id,
/// so removal says when files inside one go without a copy.
#[rstest]
#[case::edited("sub.txt", true)]
#[case::untracked("new.txt", true)]
#[case::new_pin("", false)]
fn test_remove_force_names_submodules_the_backup_leaves_out(
    mut repo: TestRepo,
    #[case] change: &str,
    #[case] left_out: bool,
) {
    let worktree_path = add_worktree_with_submodule(&mut repo, "feature-submod-dirty");
    let submodule = worktree_path.join("submod");
    if change.is_empty() {
        repo.run_git_in(&submodule, &["commit", "--allow-empty", "-m", "new pin"]);
    } else {
        std::fs::write(submodule.join(change), "uncommitted").unwrap();
    }

    let output = repo
        .wt_command()
        .args(["remove", "--force", "--foreground", "feature-submod-dirty"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("Backup created"), "{stderr}");
    assert_eq!(
        stderr.contains("▲ Backup leaves out uncommitted changes in submodule submod\n"),
        left_out,
        "{stderr}"
    );
    assert!(!worktree_path.exists());
}

/// `git submodule` fails over a clone committed without a `.gitmodules` entry.
/// `--force` still removes the worktree.
#[rstest]
fn test_remove_force_with_unmapped_clone(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature-stray");
    let source = repo.root_path().to_str().unwrap();
    repo.run_git_in(&worktree_path, &["clone", "--quiet", source, "stray"]);
    repo.run_git_in(&worktree_path, &["add", "stray"]);
    repo.run_git_in(&worktree_path, &["commit", "-m", "Commit a nested clone"]);

    let output = repo
        .wt_command()
        .args(["remove", "--force", "--foreground", "feature-stray"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!worktree_path.exists(), "{stderr}");
}

/// A refused removal (post-hook dirty/locked or fallback refusal) leaves the
/// shell in the worktree, writes no `cd` directive, and does not announce that
/// the directory was removed or is being removed in background.
#[rstest]
#[case::bg_post_hook_dirty(false, "dirty")]
#[case::fg_post_hook_dirty(true, "dirty")]
#[case::bg_post_hook_locked(false, "locked")]
#[case::fg_fallback_unmapped_gitlink(true, "fallback_gitlink")]
fn test_remove_refused_leaves_shell_in_worktree(
    mut repo: TestRepo,
    #[case] foreground: bool,
    #[case] failure_mode: &str,
) {
    if failure_mode == "fallback_gitlink" {
        fs::create_dir_all(repo.root_path().join(".git/wt")).unwrap();
        fs::write(repo.root_path().join(".git/wt/trash"), "").unwrap();
        let head = repo.git_output(&["rev-parse", "HEAD"]);
        repo.run_git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},stray"),
        ]);
        fs::create_dir_all(repo.root_path().join("stray")).unwrap();
        repo.run_git(&["commit", "-m", "Add unmapped gitlink"]);
    }
    let worktree = repo.add_worktree("feature");
    match failure_mode {
        "dirty" => repo.write_test_config("pre-remove = \"echo dirty > dirty.txt\"\n"),
        "locked" => repo.write_test_config("pre-remove = \"git worktree lock .\"\n"),
        "fallback_gitlink" => {
            fs::write(worktree.join("stray/notes.txt"), "keep").unwrap();
        }
        _ => unreachable!(),
    }

    let (cd_path, _guard) = directive_file();
    let mut cmd = repo.wt_command();
    configure_directive_file(&mut cmd, &cd_path);
    cmd.current_dir(&worktree).arg("remove");
    if foreground {
        cmd.arg("--foreground");
    }
    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(!output.status.success(), "{stderr}");
    assert!(worktree.exists(), "refused worktree must stay on disk");
    assert!(
        fs::read_to_string(&cd_path).unwrap().is_empty(),
        "refused removal must not write cd directive: {stderr}"
    );
    assert!(
        !stderr.contains("Current directory was removed"),
        "must not claim cwd was removed: {stderr}"
    );
    assert!(
        !stderr.contains("Removing feature worktree"),
        "must not announce removal before gates pass: {stderr}"
    );
}

/// A worktree whose submodule was deinitialized still keeps `.git/modules`,
/// which makes `git worktree remove` require `--force` on the fallback path.
#[rstest]
fn test_remove_fallback_removes_deinitialized_submodule(mut repo: TestRepo) {
    let worktree = add_worktree_with_submodule(&mut repo, "feature-deinit");
    repo.run_git_in(&worktree, &["submodule", "deinit", "--force", "submod"]);
    fs::create_dir_all(repo.root_path().join(".git/wt")).unwrap();
    fs::write(repo.root_path().join(".git/wt/trash"), "").unwrap();

    let output = repo
        .wt_command()
        .args(["remove", "--foreground", "feature-deinit"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        !worktree.exists(),
        "deinitialized submodule worktree stayed"
    );
}

/// When `--force --foreground` falls back to `git worktree remove --force` and
/// fails partway (deleting `.git` before hitting an unremovable directory),
/// it still prints the safety backup hints and moves the shell out.
#[cfg(unix)]
#[rstest]
fn test_remove_force_partial_fallback_failure_prints_backup_and_leaves_worktree(
    mut repo: TestRepo,
) {
    use std::os::unix::fs::PermissionsExt;

    let worktree = repo.add_worktree("feature-partial");
    fs::write(worktree.join("wip.txt"), "important wip").unwrap();
    let locked_dir = worktree.join("z_locked");
    fs::create_dir_all(&locked_dir).unwrap();
    fs::write(locked_dir.join("keep.txt"), "locked").unwrap();
    fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o555)).unwrap();
    // Skip when running as root (chmod 0555 does not block unlink).
    if fs::remove_file(locked_dir.join("keep.txt")).is_ok() {
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }

    fs::create_dir_all(repo.root_path().join(".git/wt")).unwrap();
    fs::write(repo.root_path().join(".git/wt/trash"), "").unwrap();

    let (cd_path, _guard) = directive_file();
    let mut cmd = repo.wt_command();
    configure_directive_file(&mut cmd, &cd_path);
    cmd.current_dir(&worktree)
        .args(["remove", "--force", "--foreground"]);
    let output = cmd.output().unwrap();
    let _ = fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755));

    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("Backup created @ refs/wt-backup/feature-partial"),
        "expected backup recovery hint on partial failure: {stderr}"
    );
    assert!(
        !fs::read_to_string(&cd_path).unwrap().is_empty(),
        "half-deleted worktree should still emit cd directive: {stderr}"
    );
}

/// Add a `submod` submodule cloned from a local source repository, then create
/// a worktree for `branch` with that submodule initialized.
fn add_worktree_with_submodule(repo: &mut TestRepo, branch: &str) -> PathBuf {
    let sub_source = repo.root_path().parent().unwrap().join("sub-source");
    std::fs::create_dir_all(&sub_source).unwrap();
    repo.run_git_in(&sub_source, &["init", "-b", "main"]);
    std::fs::write(sub_source.join("sub.txt"), "submodule content").unwrap();
    repo.run_git_in(&sub_source, &["add", "sub.txt"]);
    repo.run_git_in(&sub_source, &["commit", "-m", "sub init"]);

    // Add submodule to the main repo (requires protocol.file.allow=always)
    let output = repo
        .git_command()
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_source.to_str().unwrap(),
            "submod",
        ])
        .run()
        .unwrap();
    assert!(
        output.status.success(),
        "Failed to add submodule: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    repo.run_git(&["commit", "-m", "add submodule"]);

    let worktree_path = repo.add_worktree(branch);
    let output = repo
        .git_command()
        .current_dir(&worktree_path)
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ])
        .run()
        .unwrap();
    assert!(
        output.status.success(),
        "Failed to init submodule: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        worktree_path.join("submod").join("sub.txt").exists(),
        "Submodule should be initialized"
    );
    worktree_path
}

/// Regression: `Repository::remove_worktree(path, force=false)` synthesizes
/// `git worktree remove --force` for submodule worktrees, which suppresses
/// git's own dirty-file check. The method must re-validate cleanliness
/// itself right before the synthesized-force command so a file dirtied after
/// the caller's planning-time check is not silently destroyed.
#[rstest]
fn test_remove_worktree_submodule_dirty_fails_closed(mut repo: TestRepo) {
    use worktrunk::git::Repository;

    // Submodule source.
    let sub_source = repo.root_path().parent().unwrap().join("sub-source-dirty");
    std::fs::create_dir_all(&sub_source).unwrap();
    repo.run_git_in(&sub_source, &["init", "-b", "main"]);
    std::fs::write(sub_source.join("sub.txt"), "submodule content").unwrap();
    repo.run_git_in(&sub_source, &["add", "sub.txt"]);
    repo.run_git_in(&sub_source, &["commit", "-m", "sub init"]);

    std::fs::write(repo.root_path().join("tracked.txt"), "original\n").unwrap();
    repo.run_git(&["add", "tracked.txt"]);
    repo.run_git(&["commit", "-m", "add tracked file"]);

    let output = repo
        .git_command()
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_source.to_str().unwrap(),
            "submod",
        ])
        .run()
        .unwrap();
    assert!(
        output.status.success(),
        "Failed to add submodule: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    repo.run_git(&["commit", "-m", "add submodule"]);

    let worktree_path = repo.add_worktree("feature-submod-dirty");
    let output = repo
        .git_command()
        .current_dir(&worktree_path)
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ])
        .run()
        .unwrap();
    assert!(
        output.status.success(),
        "Failed to init submodule: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Simulate the TOCTOU window: a tracked file is modified after the
    // caller's clean check but before remove_worktree's destructive step.
    std::fs::write(worktree_path.join("tracked.txt"), "DIRTIED\n").unwrap();

    let repo_api = Repository::at(repo.root_path()).unwrap();
    let result = repo_api.remove_worktree(&worktree_path, /* force */ false);

    assert!(
        result.is_err(),
        "remove_worktree must fail closed when a submodule worktree is dirty \
         (synthesized --force would otherwise destroy the change)"
    );
    assert!(
        worktree_path.exists(),
        "submodule worktree must be preserved, not force-removed"
    );
    assert_eq!(
        std::fs::read_to_string(worktree_path.join("tracked.txt")).unwrap(),
        "DIRTIED\n",
        "the post-check modification must be intact (not destroyed)"
    );
}

/// `submodule.<name>.ignore=all` is a display preference, not permission to
/// delete modifications inside an initialized submodule. This is especially
/// important because Worktrunk must internally force Git's worktree removal
/// when initialized submodules are present.
#[rstest]
fn test_remove_refuses_dirty_submodule_hidden_by_user_config(mut repo: TestRepo) {
    let sub_source = repo.root_path().parent().unwrap().join("sub-source-hidden");
    fs::create_dir_all(&sub_source).unwrap();
    repo.run_git_in(&sub_source, &["init", "-b", "main"]);
    fs::write(sub_source.join("sub.txt"), "submodule content").unwrap();
    repo.run_git_in(&sub_source, &["add", "sub.txt"]);
    repo.run_git_in(&sub_source, &["commit", "-m", "sub init"]);

    let output = repo
        .git_command()
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_source.to_str().unwrap(),
            "submod",
        ])
        .run()
        .unwrap();
    assert!(
        output.status.success(),
        "Failed to add submodule: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    repo.run_git(&["commit", "-m", "add submodule"]);

    let worktree_path = repo.add_worktree("feature-submod-hidden-dirty");
    let output = repo
        .git_command()
        .current_dir(&worktree_path)
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ])
        .run()
        .unwrap();
    assert!(
        output.status.success(),
        "Failed to init submodule: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    repo.run_git(&["config", "submodule.submod.ignore", "all"]);
    let changed_file = worktree_path.join("submod/sub.txt");
    fs::write(&changed_file, "DIRTIED\n").unwrap();

    let hidden = repo
        .git_command()
        .current_dir(&worktree_path)
        .args(["status", "--porcelain"])
        .run()
        .unwrap();
    assert!(
        hidden.stdout.is_empty(),
        "the fixture must demonstrate that the user setting hides the dirty submodule"
    );
    let forced = repo
        .git_command()
        .current_dir(&worktree_path)
        .args(["status", "--porcelain", "--ignore-submodules=none"])
        .run()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&forced.stdout).contains("submod"),
        "the explicit safety query must reveal the dirty submodule"
    );

    let output = repo
        .wt_command()
        .args(["remove", "--foreground", "feature-submod-hidden-dirty"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "remove must refuse a dirty submodule hidden by config; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("submod"),
        "the refusal must name the dirty submodule; stderr:\n{stderr}"
    );
    assert!(
        worktree_path.exists(),
        "the hidden dirty submodule's worktree must be preserved"
    );
    assert_eq!(
        fs::read_to_string(changed_file).unwrap(),
        "DIRTIED\n",
        "the hidden submodule change must remain recoverable"
    );
}

// ============================================================================
// Docs-page example snapshot
//
// See tests/integration_tests/merge.rs header comment for the docs-example
// convention — `<!-- wt remove (docs-example) -->` in `src/cli/mod.rs`.
// ============================================================================

/// `wt remove` example for `docs/src/content/docs/remove.md` — pre-remove hook running
/// `flyctl scale count 0`, background cleanup.
#[rstest]
fn test_docs_remove_pre_remove_hook(mut repo: TestRepo) {
    repo.run_git(&["config", "worktrunk.hints.worktree-path", "true"]);

    let bin_dir = repo.root_path().join(".bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    crate::common::mock_commands::MockConfig::new("flyctl")
        .command(
            "scale",
            crate::common::mock_commands::MockResponse::output("Scaling app to 0 machines\n"),
        )
        .write(&bin_dir);

    repo.write_project_config(
        r#"[[pre-remove]]
cleanup = "flyctl scale count 0"
"#,
    );
    repo.run_git(&["add", ".config", ".bin"]);
    repo.run_git(&["commit", "-m", "Add project config"]);

    let api_wt = repo.add_worktree("api");

    let directive_file = repo
        .root_path()
        .parent()
        .unwrap()
        .join(".wt-directive-docs-remove");
    std::fs::write(&directive_file, "").unwrap();

    let bin_dir_str = bin_dir.to_string_lossy().into_owned();
    let directive_file_str = directive_file.to_string_lossy().into_owned();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        assert_cmd_snapshot!("docs_remove_pre_remove_hook", {
            let mut cmd = make_snapshot_cmd(&repo, "remove", &["--yes"], Some(&api_wt));
            crate::common::prepend_path(&mut cmd, &bin_dir);
            cmd.env("WORKTRUNK_TEST_MOCK_CONFIG_DIR", &bin_dir_str);
            cmd.env("WORKTRUNK_DIRECTIVE_CD_FILE", &directive_file_str);
            cmd
        });
    });
}

// ============================================================================
// --format=json
// ============================================================================

/// Removing the current worktree by omitting the branch takes a separate
/// single-worktree path from the named removals above, with its own
/// `--format=json` emission. The shape must match: one array, one item.
///
/// Removal stays backgrounded: `wt` runs with the doomed worktree as its cwd,
/// and Windows refuses to delete a directory a live process is sitting in, so
/// `--foreground` would make this a Windows-only failure. The JSON is emitted
/// either way — the execution mode picks who deletes, not who reports.
#[rstest]
fn test_remove_json_current_worktree_no_args(mut repo: TestRepo) {
    use crate::common::wait_for_worktree_removed;

    repo.commit("initial");
    let feature_wt = repo.add_worktree("feature");

    let output = repo
        .wt_command()
        .args(["remove", "--format=json", "--yes"])
        .current_dir(&feature_wt)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "remove should succeed:\n{stderr}");

    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    let items = json.as_array().unwrap();
    assert_eq!(items.len(), 1, "one worktree removed, one item:\n{stderr}");
    assert_eq!(items[0]["branch"], "feature");

    wait_for_worktree_removed(&feature_wt);
}

#[rstest]
fn test_remove_json(mut repo: TestRepo) {
    repo.commit("initial");
    repo.add_worktree("feature");

    let output = repo
        .wt_command()
        .args([
            "remove",
            "feature",
            "--format=json",
            "--yes",
            "--foreground",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());

    let mut settings = insta::Settings::clone_current();
    settings.add_filter(r#""path": "[^"]*""#, r#""path": "<PATH>""#);
    settings.bind(|| {
        assert_snapshot!(String::from_utf8_lossy(&output.stdout));
    });
}

/// A branch lock fails deletion after the worktree was already removed.
/// The partial result must report both facts on foreground and staged removal.
#[rstest]
#[case::foreground(true)]
#[case::background(false)]
fn test_remove_json_branch_failure_has_partial_result(
    mut repo: TestRepo,
    #[case] foreground: bool,
) {
    let worktree = repo.add_worktree("feature");
    fs::write(
        repo.root_path().join(".git/refs/heads/feature.lock"),
        "locked",
    )
    .unwrap();
    let mut command = repo.wt_command();
    command.args(["remove", "feature", "--format=json", "--yes", "--no-hooks"]);
    if foreground {
        command.arg("--foreground");
    }
    let output = command.output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json[0]["branch"], "feature");
    assert_eq!(json[0]["branch_outcome"], "retained_failed");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("lock"),
        "{json}"
    );
    assert!(!worktree.exists());
    repo.run_git(&["rev-parse", "--verify", "refs/heads/feature"]);
}

#[rstest]
fn test_remove_json_branch_only(repo: TestRepo) {
    repo.commit("initial");
    // Create a branch without a worktree (already merged into main)
    repo.git_command()
        .args(["branch", "orphan-branch"])
        .run()
        .unwrap();

    let output = repo
        .wt_command()
        .args([
            "remove",
            "orphan-branch",
            "--format=json",
            "--yes",
            "--foreground",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());

    assert_snapshot!(String::from_utf8_lossy(&output.stdout));
}

/// Force-delete bypasses integration checks, but must still report a retained
/// branch when Git refuses its ref transaction.
#[rstest]
fn test_remove_json_force_branch_failure(repo: TestRepo) {
    repo.create_branch("locked-branch");
    fs::write(
        repo.root_path().join(".git/refs/heads/locked-branch.lock"),
        "locked",
    )
    .unwrap();
    let output = repo
        .wt_command()
        .args(["remove", "locked-branch", "-D", "--format=json", "--yes"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result.as_array().unwrap().len(), 1, "{result}");
    assert_eq!(result[0]["branch"], "locked-branch");
    assert_eq!(result[0]["kind"], "branch_only");
    assert_eq!(result[0]["branch_outcome"], "retained_failed");
    assert!(String::from_utf8_lossy(&output.stderr).contains("lock"));
    repo.run_git(&["rev-parse", "--verify", "refs/heads/locked-branch"]);
}

/// `--format=json` carries the detached worktree too. The human output names it
/// on stderr, which a script consuming stdout never sees — and "a script
/// checking the exit code sees a clean run" is half of what #3769 reported.
#[rstest]
fn test_remove_json_reports_detached_worktree(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("json-detached");
    repo.detach_head_in_worktree("json-detached");

    let output = repo
        .wt_command()
        .args([
            "remove",
            "json-detached",
            "--format=json",
            "--yes",
            "--foreground",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());

    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    let entry = &json[0];
    assert_eq!(entry["kind"], "branch_only");
    assert_eq!(
        entry["detached_worktree"]
            .as_str()
            .map(std::path::Path::new),
        Some(worktree_path.as_path()),
        "json must name the directory the removal left behind: {json}"
    );
}

/// Naming the detached worktree by path alongside the branch — the removal the
/// hint above suggests — removes that directory in the same run, so the
/// branch-only removal must not report it as left behind.
#[rstest]
fn test_remove_branch_and_its_detached_worktree_together(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("both-detached");
    repo.detach_head_in_worktree("both-detached");

    let output = repo
        .wt_command()
        .args([
            "remove",
            "both-detached",
            worktree_path.to_str().unwrap(),
            "--format=json",
            "--yes",
            "--foreground",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!worktree_path.exists(), "detached worktree must be removed");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("a detached worktree is @"),
        "must not point at a directory this run removed; stderr:\n{stderr}"
    );
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    let branch_only = json
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "branch_only")
        .unwrap_or_else(|| panic!("expected a branch_only entry: {json}"));
    assert!(
        branch_only["detached_worktree"].is_null(),
        "json must not name a directory this run removed: {json}"
    );
}

#[cfg(not(target_os = "windows"))]
#[rstest]
fn test_remove_json_multi_with_branch_only(mut repo: TestRepo) {
    repo.commit("initial");
    repo.add_worktree("wt-feature");
    // Create a branch without a worktree
    repo.git_command()
        .args(["branch", "orphan-branch"])
        .run()
        .unwrap();

    let output = repo
        .wt_command()
        .args([
            "remove",
            "wt-feature",
            "orphan-branch",
            "--format=json",
            "--yes",
            "--foreground",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());

    let mut settings = insta::Settings::clone_current();
    settings.add_filter(r#""path": "[^"]*""#, r#""path": "<PATH>""#);
    settings.bind(|| {
        assert_snapshot!(String::from_utf8_lossy(&output.stdout));
    });
}

/// Multi-remove with current worktree in the target list exercises the
/// `plans.current` JSON path (deferred removal, last in output).
#[cfg(not(target_os = "windows"))]
#[rstest]
fn test_remove_json_multi_with_current(mut repo: TestRepo) {
    repo.commit("initial");
    repo.add_worktree("other-feature");
    let current_wt = repo.add_worktree("current-feature");

    let output = repo
        .wt_command()
        .args([
            "remove",
            "other-feature",
            "current-feature",
            "--format=json",
            "--yes",
            "--foreground",
        ])
        .current_dir(&current_wt)
        .output()
        .unwrap();
    assert!(output.status.success());

    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    let items = json.as_array().unwrap();
    assert_eq!(items.len(), 2);

    // other-feature removed first (plans.others), current-feature last (plans.current)
    assert_eq!(items[0]["branch"], "other-feature");
    assert_eq!(items[0]["kind"], "worktree");
    assert_eq!(items[1]["branch"], "current-feature");
    assert_eq!(items[1]["kind"], "worktree");
}

/// `branch_outcome` reports what execution did, not what the plan intended,
/// and names *why* the branch survived.
///
/// The planner sees `feature` at main's tip and intends to delete it. A
/// `pre-remove` hook then commits on the branch, so the SafeDelete's re-check
/// against fresh refs finds it unmerged and declines — the worktree goes, the
/// branch stays. Reporting the plan here would tell a script the branch was
/// deleted while it is still on disk, and reporting a bare `false` would leave
/// it unable to tell this from a retention it asked for.
#[rstest]
fn test_remove_json_branch_outcome_reflects_execution(mut repo: TestRepo) {
    use crate::common::wait_for_worktree_removed;

    repo.commit("initial");
    // Same commit as main — integrated, so the plan intends to delete it.
    let feature_wt = repo.add_worktree("feature");

    // Runs in the worktree being removed, after planning, and leaves the
    // worktree clean so the removal itself still succeeds. Resolved from the
    // invoking worktree's config (the repo root), so it needn't be committed.
    repo.write_project_config(
        r#"pre-remove = "printf raced > raced.txt && git add raced.txt && git commit -m raced""#,
    );

    let output = repo
        .wt_command()
        .args(["remove", "feature", "--format=json", "--yes"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "remove should succeed:\n{stderr}");

    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    let items = json.as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["branch"], "feature");
    assert_eq!(
        items[0]["branch_outcome"], "retained_unmerged",
        "branch_outcome must report the declined deletion and its reason, not the plan's intent:\n{stderr}",
    );

    wait_for_worktree_removed(&feature_wt);
    repo.run_git(&["rev-parse", "--verify", "refs/heads/feature"]);
    let tip = repo.git_output(&["show", "--format=", "--name-only", "refs/heads/feature"]);
    assert!(
        tip.lines().any(|line| line == "raced.txt"),
        "the hook's commit must be the branch tip, or the divergence never happened:\n{tip}",
    );

    assert!(
        stderr.contains("Removed worktree but kept branch feature (not integrated)"),
        "the surviving branch must be surfaced, not left silent:\n{stderr}",
    );
}

/// A retention the caller asked for reads differently from one a guard forced.
///
/// This is the contrast the old `branch_deleted` boolean could not draw: both
/// this run and the declined deletion above left the branch standing and
/// reported `false`, so an orchestrator could not tell "I asked you to keep
/// it" from "I could not safely delete it". `--no-delete-branch` never
/// attempts a deletion, so nothing is retained — there is no outcome to name.
#[rstest]
fn test_remove_json_branch_outcome_distinguishes_requested_retention(mut repo: TestRepo) {
    repo.commit("initial");
    repo.add_worktree("feature");

    let output = repo
        .wt_command()
        .args([
            "remove",
            "feature",
            "--no-delete-branch",
            "--format=json",
            "--yes",
            "--foreground",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "remove should succeed:\n{stderr}");

    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    let items = json.as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["branch"], "feature");
    assert_eq!(
        items[0]["branch_outcome"], "not_attempted",
        "a retention the caller asked for is not a deletion that was refused:\n{stderr}",
    );

    repo.run_git(&["rev-parse", "--verify", "refs/heads/feature"]);
}

/// The detached legacy fallback also corrects a broken deletion promise.
///
/// When the rename-into-trash fast path fails, the removal falls back to a
/// detached `git worktree remove`, followed by the Rust branch-deletion child
/// planned in the foreground. A `pre-remove` hook that advances
/// the branch makes the integration re-check decline the tail, so the branch
/// definitively survives while the progress message already promised
/// "worktree & branch". That survival must be warned and reported, exactly as
/// on the fast path.
///
/// The fast path is forced to fail portably by planting a *file* where the
/// trash directory belongs: `stage_worktree_removal`'s `create_dir_all` fails
/// (ignored) and the rename into a non-directory fails on every OS.
#[rstest]
fn test_remove_fallback_warns_when_no_cas_tail(mut repo: TestRepo) {
    repo.commit("initial");
    let feature_wt = repo.add_worktree("feature");

    // Occupy the trash path with a file so the rename-into-trash fast path
    // cannot stage, forcing the detached-fallback arm.
    let wt_dir = repo.root_path().join(".git").join("wt");
    std::fs::create_dir_all(&wt_dir).unwrap();
    std::fs::write(wt_dir.join("trash"), b"not a directory").unwrap();

    // Same divergence as the fast-path test above: planner sees `feature`
    // integrated, the hook then commits on it, the re-check declines.
    repo.write_project_config(
        r#"pre-remove = "printf raced > raced.txt && git add raced.txt && git commit -m raced""#,
    );

    let output = repo
        .wt_command()
        .args(["remove", "feature", "--format=json", "--yes"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(output.status.success(), "remove should succeed:\n{stderr}");

    assert!(
        stderr.contains("Removed worktree but kept branch feature (not integrated)"),
        "the fallback must correct the deletion promise, not stay silent:\n{stderr}",
    );
    // Discriminates fallback from fast path (which prints the same warning):
    // staging would have replaced the planted file with a real trash
    // directory, so the file surviving proves the rename never staged.
    assert!(
        wt_dir.join("trash").is_file(),
        "the planted trash file should have kept the fast path from staging",
    );
    let json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    assert_eq!(
        json.as_array().unwrap()[0]["branch_outcome"],
        "retained_unmerged",
        "a survival known in the foreground is not a deferral:\n{stderr}",
    );
    // The branch survives with the hook's commit as its tip; the worktree
    // directory itself is the detached process's job, so it isn't asserted.
    repo.run_git(&["rev-parse", "--verify", "refs/heads/feature"]);
    let tip = repo.git_output(&["show", "--format=", "--name-only", "refs/heads/feature"]);
    assert!(
        tip.lines().any(|line| line == "raced.txt"),
        "the hook's commit must be the branch tip, or the divergence never happened:\n{tip}",
    );
    let _ = feature_wt;
}

/// Regression: integration check ORs over local AND upstream. A branch merged
/// into LOCAL `main` must still be detected as integrated when `main` and
/// `origin/main` have diverged — symmetric to
/// `test_remove_squash_merged_on_remote_when_local_main_diverged`, which
/// covers the merged-on-remote side.
#[rstest]
fn test_remove_merged_locally_when_upstream_diverged(#[from(repo_with_remote)] repo: TestRepo) {
    let remote_path = repo.remote_path().unwrap().to_path_buf();

    // Advance origin/main with a remote-only commit so local and upstream diverge.
    let github_sim = repo.home_path().join("github-sim-local-merge");
    repo.run_git_in(
        repo.home_path(),
        &[
            "clone",
            remote_path.to_str().unwrap(),
            "github-sim-local-merge",
        ],
    );
    std::fs::write(github_sim.join("remote-only.txt"), "remote only").unwrap();
    repo.run_git_in(&github_sim, &["add", "remote-only.txt"]);
    repo.run_git_in(&github_sim, &["commit", "-m", "Remote-only main commit"]);
    repo.run_git_in(&github_sim, &["push", "origin", "main"]);

    // Create a feature branch off the original main and merge it locally
    // (no fetch yet, so local main moves while origin/main stays at the
    // original tip in our local view).
    repo.run_git(&["checkout", "-b", "feature-local-merge"]);
    std::fs::write(repo.root_path().join("feature.txt"), "feature").unwrap();
    repo.run_git(&["add", "feature.txt"]);
    repo.run_git(&["commit", "-m", "Add feature"]);
    repo.run_git(&["checkout", "main"]);
    repo.run_git(&["merge", "--ff-only", "feature-local-merge"]);

    // Now fetch — origin/main holds the remote commit, local main holds the
    // feature merge, neither is an ancestor of the other.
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
        "local main should not be an ancestor of origin/main"
    );
    assert!(
        !repo
            .git_command()
            .args(["merge-base", "--is-ancestor", "origin/main", "main"])
            .run()
            .unwrap()
            .status
            .success(),
        "origin/main should not be an ancestor of local main"
    );

    // Remove the feature branch — should detect integration via local main
    // even though origin/main does not contain the feature commit.
    let output = make_snapshot_cmd(&repo, "remove", &["feature-local-merge"], None)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(
        output.status.success(),
        "remove should succeed\nstderr:\n{stderr}",
    );
    assert!(
        !stderr.contains("Branch unmerged"),
        "integration check must detect local merges, not just upstream\nstderr:\n{stderr}",
    );

    let branch_still_exists = repo
        .git_command()
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/heads/feature-local-merge",
        ])
        .run()
        .unwrap();
    assert!(
        !branch_still_exists.status.success(),
        "feature branch should be deleted after detection via local main"
    );
}

// ============================================================================
// Shared-branch retention
//
// A branch reaches two worktrees only through `git worktree add --force`, which
// worktrunk never runs itself. Once it has, deleting the ref orphans whichever
// checkout wt didn't remove: `git update-ref -d` is a compare-and-swap on the
// ref alone and, unlike `git branch -d`, doesn't refuse a ref that's checked
// out. The survivor is left at a null OID with an unresolvable `HEAD`, so every
// test here asserts on the survivor's `HEAD`, not just on the branch.
// ============================================================================

/// Assert `worktree` still resolves `HEAD` to a commit — the corruption a
/// deleted-but-checked-out branch leaves behind.
#[track_caller]
fn assert_not_orphaned(repo: &TestRepo, worktree: &std::path::Path, context: &str) {
    let head = repo
        .git_command()
        .args(["rev-parse", "--verify", "HEAD"])
        .current_dir(worktree)
        .run()
        .unwrap();
    assert!(
        head.status.success(),
        "surviving worktree must resolve HEAD to a commit, not a deleted branch\n{context}",
    );
}

#[track_caller]
fn assert_branch_exists(repo: &TestRepo, branch: &str, expected: bool, context: &str) {
    let found = repo
        .git_command()
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .run()
        .unwrap()
        .status
        .success();
    assert_eq!(found, expected, "branch {branch} presence\n{context}");
}

/// Run `wt remove` with `args`, returning ANSI-stripped stderr.
fn run_remove(repo: &TestRepo, args: &[&str]) -> String {
    let output = repo.wt_command().arg("remove").args(args).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(
        output.status.success(),
        "wt remove {args:?} should succeed\nstderr:\n{stderr}",
    );
    stderr
}

/// Naming a duplicate by its path removes exactly that worktree — resolving the
/// path back to a branch would target git's first-listed checkout instead — and
/// retains the branch the survivor still holds.
#[rstest]
fn test_remove_duplicate_checkout_by_path_retains_survivor(mut repo: TestRepo) {
    use crate::common::wait_for_worktree_removed;

    let survivor = repo.add_worktree("feature");
    let dup = add_force_duplicate(&repo, "feature", "feature-dup");

    let stderr = run_remove(&repo, &[dup.to_str().unwrap()]);

    wait_for_worktree_removed(&dup);
    assert!(
        survivor.exists(),
        "only the named worktree should be removed\nstderr:\n{stderr}",
    );
    assert_branch_exists(&repo, "feature", true, &stderr);
    assert_not_orphaned(&repo, &survivor, &stderr);
    assert!(
        stderr.contains("retained") && stderr.contains("still checked out"),
        "output should explain the branch was retained\nstderr:\n{stderr}",
    );
}

/// Removing a duplicated branch *by name* resolves to git's first-listed
/// worktree and removes that one, still retaining the shared branch rather than
/// orphaning the other checkout.
#[rstest]
fn test_remove_duplicate_checkout_by_name_retains_branch(mut repo: TestRepo) {
    use crate::common::wait_for_worktree_removed;

    let first = repo.add_worktree("feature");
    let dup = add_force_duplicate(&repo, "feature", "feature-dup");

    let stderr = run_remove(&repo, &["feature"]);

    wait_for_worktree_removed(&first);
    assert_branch_exists(&repo, "feature", true, &stderr);
    assert_not_orphaned(&repo, &dup, &stderr);
}

/// `-D` overrides every other retention wt has, but it can't override this one:
/// the ref is live in another worktree, so honoring it would corrupt that
/// worktree. The refusal warns rather than passing silently.
///
/// `--foreground` so the retention is also exercised on the synchronous
/// removal path; the other tests here take the background one.
#[rstest]
fn test_remove_force_delete_refused_while_branch_is_shared(mut repo: TestRepo) {
    let survivor = repo.add_worktree("feature");
    let dup = add_force_duplicate(&repo, "feature", "feature-dup");

    let stderr = run_remove(&repo, &[dup.to_str().unwrap(), "-D", "--foreground"]);

    assert!(
        !dup.exists(),
        "foreground removal should finish before returning\nstderr:\n{stderr}",
    );
    assert_branch_exists(&repo, "feature", true, &stderr);
    assert_not_orphaned(&repo, &survivor, &stderr);
    assert!(
        stderr.contains("retained despite -D"),
        "a refused -D must say so, not retain silently\nstderr:\n{stderr}",
    );
}

/// The missing-directory fallback reaches the same ref deletion, so it needs the
/// same guard: the target's own entry is stale, but the sibling's checkout is
/// live and would be orphaned.
#[rstest]
fn test_remove_pruned_dir_with_sibling_checkout_retains_branch(mut repo: TestRepo) {
    // `feature` has no commits beyond main, so it's integrated and would be
    // deleted by the branch-only fallback absent the sibling guard.
    let survivor = repo.add_worktree("feature");
    let dup = add_force_duplicate(&repo, "feature", "feature-dup");
    std::fs::remove_dir_all(&dup).unwrap();

    let stderr = run_remove(&repo, &[dup.to_str().unwrap()]);

    assert_branch_exists(&repo, "feature", true, &stderr);
    assert_not_orphaned(&repo, &survivor, &stderr);
    assert!(
        stderr.contains("Pruned stale worktree")
            && stderr.contains("retained")
            && stderr.contains("still checked out"),
        "output should report the prune and explain the branch was retained\nstderr:\n{stderr}",
    );
}

/// The mirror image: a *stale* duplicate entry alongside one live checkout. The
/// live checkout is the one being removed, so nothing survives to be orphaned
/// and the branch is deleted as usual. Retaining here would strand the branch
/// and name a directory that no longer exists.
#[rstest]
fn test_remove_last_live_checkout_deletes_branch(mut repo: TestRepo) {
    use crate::common::wait_for_worktree_removed;

    let live = repo.add_worktree("feature");
    let stale = add_force_duplicate(&repo, "feature", "feature-dup");
    std::fs::remove_dir_all(&stale).unwrap();

    let stderr = run_remove(&repo, &[live.to_str().unwrap()]);

    wait_for_worktree_removed(&live);
    assert_branch_exists(&repo, "feature", false, &stderr);
    assert!(
        !stderr.contains("still checked out"),
        "a stale entry is not a checkout to retain the branch for\nstderr:\n{stderr}",
    );
}

/// Planning sees one checkout, then an approved `pre-remove` hook creates a
/// duplicate. The final topology guard must retain the branch and report the
/// actual checkout race, not mislabel it as ref movement or failed integration.
#[rstest]
fn test_pre_remove_hook_new_checkout_retains_branch(mut repo: TestRepo) {
    let survivor = repo
        .root_path()
        .parent()
        .unwrap()
        .join("repo.feature-hook-survivor");
    let hook = "git worktree add --force ../repo.feature-hook-survivor feature-hook-checkout";
    repo.write_project_config(&format!("pre-remove = {hook:?}"));
    repo.commit("Add config");
    repo.write_test_approvals(&format!(
        r#"[projects."../origin"]
approved-commands = [{hook:?}]
"#
    ));
    let removed = repo.add_worktree("feature-hook-checkout");

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        assert_cmd_snapshot!(
            "remove_pre_remove_hook_new_checkout_retains_branch",
            make_snapshot_cmd(
                &repo,
                "remove",
                &["--foreground", "feature-hook-checkout"],
                None,
            )
        );
    });

    assert!(
        !removed.exists(),
        "the originally planned worktree is removed"
    );
    assert_branch_exists(&repo, "feature-hook-checkout", true, "snapshot above");
    assert_not_orphaned(&repo, &survivor, "snapshot above");
}

/// Assert git still tracks `branch`'s worktree — that its `.git/worktrees/<id>`
/// admin dir survived a neighbouring removal.
fn assert_still_registered(repo: &TestRepo, branch: &str) {
    let listed = repo
        .git_command()
        .args(["worktree", "list", "--porcelain"])
        .run()
        .unwrap();
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(
        listed.contains(&format!("branch refs/heads/{branch}")),
        "worktree for `{branch}` must still be registered\n{listed}"
    );
}

/// Displace a worktree's directory, as an unmounted volume or a half-finished
/// `mv` would, and return the path it was parked at.
fn displace(worktree: &std::path::Path) -> std::path::PathBuf {
    let parked = worktree.parent().unwrap().join("displaced-elsewhere");
    std::fs::rename(worktree, &parked).unwrap();
    parked
}

/// A removal clears the metadata for the worktree it was asked to remove, and
/// for no other.
///
/// `git worktree prune` takes no path filter: it unregisters every entry whose
/// directory it cannot find at that instant. A sibling that is merely absent is
/// indistinguishable from a deleted one, so a repo-wide sweep would take its
/// `.git/worktrees/<id>` admin dir too — discarding the index, `ORIG_HEAD`, the
/// per-worktree refs, and any in-progress rebase. `git worktree repair` cannot
/// rebuild those, so the removal has to name its target.
#[rstest]
fn test_remove_spares_absent_sibling(mut repo: TestRepo) {
    let victim = repo.add_worktree("victim");
    let bystander = repo.add_worktree("bystander");
    let parked = displace(&bystander);

    run_remove(&repo, &["--foreground", "victim"]);
    assert!(!victim.exists(), "the named worktree should be gone");

    // The bystander's volume comes back.
    std::fs::rename(&parked, &bystander).unwrap();
    assert_still_registered(&repo, "bystander");
}

/// The same guarantee on the missing-directory route: `wt remove` on a worktree
/// whose directory is already gone degrades to a branch-only deletion, and the
/// stale-metadata cleanup that precedes it must also spare a displaced sibling.
#[rstest]
fn test_remove_stale_entry_spares_absent_sibling(mut repo: TestRepo) {
    let victim = repo.add_worktree("victim");
    let bystander = repo.add_worktree("bystander");
    std::fs::remove_dir_all(&victim).unwrap();
    let parked = displace(&bystander);

    run_remove(&repo, &["--foreground", "victim"]);

    std::fs::rename(&parked, &bystander).unwrap();
    assert_still_registered(&repo, "bystander");

    // The entry that was actually targeted is the one that went.
    let listed = repo
        .git_command()
        .args(["worktree", "list", "--porcelain"])
        .run()
        .unwrap();
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(
        !listed.contains("branch refs/heads/victim"),
        "the stale entry should have been pruned\n{listed}"
    );
}

/// An unreadable index prevents normal removal, but disclosure must not veto
/// explicitly forced removal that Git itself permits. Neighboring data and
/// the retained branch remain intact.
#[rstest]
fn test_force_remove_with_corrupt_index_reports_unreadable_status(mut repo: TestRepo) {
    let mut target = None;
    let mut target_index = None;
    for branch in ["corrupt-index", "git-force-control"] {
        let worktree = repo.add_worktree(branch);
        fs::write(worktree.join("untracked.txt"), "keep until forced\n").unwrap();
        let output = repo
            .git_command()
            .args(["rev-parse", "--absolute-git-dir"])
            .current_dir(&worktree)
            .run()
            .unwrap();
        assert!(output.status.success());
        let index = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim()).join("index");
        fs::write(&index, "bad").unwrap();
        let status = repo
            .git_command()
            .args(["status", "--porcelain"])
            .current_dir(&worktree)
            .run()
            .unwrap();
        assert_eq!(status.status.code(), Some(128));
        if branch == "git-force-control" {
            let removal = repo
                .git_command()
                .args(["worktree", "remove", "--force"])
                .arg(&worktree)
                .run()
                .unwrap();
            assert!(
                removal.status.success(),
                "{}",
                String::from_utf8_lossy(&removal.stderr)
            );
            assert!(!worktree.exists());
        } else {
            target = Some(worktree);
            target_index = Some(index);
        }
    }
    let worktree = target.unwrap();
    let index = target_index.unwrap();
    let branch_head = repo.git_output(&["rev-parse", "refs/heads/corrupt-index"]);
    let sentinel = repo.root_path().join("main-only.txt");
    fs::write(&sentinel, "main worktree data\n").unwrap();
    let refusal = repo
        .wt_command()
        .args([
            "remove",
            "corrupt-index",
            "--foreground",
            "--no-delete-branch",
        ])
        .output()
        .unwrap();
    assert!(!refusal.status.success());
    assert_eq!(fs::read(&index).unwrap(), b"bad");
    assert_eq!(
        fs::read_to_string(worktree.join("untracked.txt")).unwrap(),
        "keep until forced\n"
    );
    let removal = repo
        .wt_command()
        .args([
            "remove",
            "corrupt-index",
            "--foreground",
            "--no-delete-branch",
            "--force",
        ])
        .output()
        .unwrap();
    assert!(
        removal.status.success(),
        "{}",
        String::from_utf8_lossy(&removal.stderr)
    );
    assert!(!worktree.exists());
    assert!(!index.exists());
    assert_eq!(
        repo.git_output(&["rev-parse", "refs/heads/corrupt-index"]),
        branch_head
    );
    assert_eq!(
        fs::read_to_string(&sentinel).unwrap(),
        "main worktree data\n"
    );
    setup_snapshot_settings(&repo).bind(|| {
        assert_snapshot!(
            "force_remove_corrupt_index",
            String::from_utf8_lossy(&removal.stderr)
        );
    });
}

/// A status probe that a signal killed says nothing about the worktree, so
/// force removal refuses it rather than discard changes without their backup.
#[cfg(unix)]
#[rstest]
#[case::foreground(true, false)]
#[case::background(false, false)]
#[case::detached_foreground(true, true)]
fn test_force_remove_killed_status_preserves_worktrees(
    mut repo: TestRepo,
    #[case] foreground: bool,
    #[case] detached: bool,
) {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;

    let signal = nix::libc::SIGKILL;

    let worktree = repo.add_worktree("interrupted-status");
    let later_worktree = repo.add_worktree("later-worktree");
    fs::write(worktree.join("untracked.txt"), "preserve this data\n").unwrap();
    fs::write(
        later_worktree.join("untracked.txt"),
        "preserve later data\n",
    )
    .unwrap();
    let branch_head = repo.git_output(&["rev-parse", "refs/heads/interrupted-status"]);
    if detached {
        repo.detach_head_in_worktree("interrupted-status");
        repo.run_git(&["branch", "-d", "interrupted-status"]);
        let symbolic_head = repo
            .git_command()
            .args(["symbolic-ref", "--quiet", "HEAD"])
            .current_dir(&worktree)
            .run()
            .unwrap();
        assert_eq!(symbolic_head.status.code(), Some(1));
        assert_eq!(
            repo.git_command()
                .args([
                    "show-ref",
                    "--verify",
                    "--quiet",
                    "refs/heads/interrupted-status"
                ])
                .run()
                .unwrap()
                .status
                .code(),
            Some(1)
        );
    }
    let worktrees_before = repo.git_output(&["worktree", "list", "--porcelain"]);
    let trash_dir = crate::common::resolve_git_common_dir(repo.root_path()).join("wt/trash");
    assert!(worktrunk::git::staged_trash_entries(&trash_dir).is_empty());
    let monitor = repo.root_path().join(".git/interrupt-status");
    fs::write(
        &monitor,
        format!("#!/bin/sh\nkill -{signal} \"$PPID\"\nexit 0\n"),
    )
    .unwrap();
    fs::set_permissions(&monitor, fs::Permissions::from_mode(0o755)).unwrap();
    repo.run_git(&["config", "core.fsmonitor", monitor.to_str().unwrap()]);

    // Git invokes a real fsmonitor hook during status; the hook interrupts
    // only its own parent Git process, never the test or Worktrunk process.
    let status = repo
        .git_command()
        .args(["status", "--porcelain"])
        .current_dir(&worktree)
        .run()
        .unwrap();
    assert_eq!(status.status.signal(), Some(signal));

    let mut command = repo.wt_command();
    let target = if detached {
        worktree.to_str().unwrap()
    } else {
        "interrupted-status"
    };
    command.args([
        "remove",
        target,
        "later-worktree",
        "--no-delete-branch",
        "--force",
    ]);
    if foreground {
        command.arg("--foreground");
    }
    let removal = command.output().unwrap();
    assert_eq!(
        removal.status.code(),
        Some(5),
        "{}",
        String::from_utf8_lossy(&removal.stderr)
    );
    assert_eq!(
        fs::read_to_string(worktree.join("untracked.txt")).unwrap(),
        "preserve this data\n"
    );
    assert!(worktree.join(".git").is_file());
    assert!(later_worktree.join(".git").is_file());
    assert_eq!(
        worktrunk::git::staged_trash_entries(&trash_dir),
        Vec::<std::path::PathBuf>::new(),
        "neither worktree may be staged for deletion"
    );
    assert_eq!(
        fs::read_to_string(later_worktree.join("untracked.txt")).unwrap(),
        "preserve later data\n"
    );
    assert_eq!(
        repo.git_output(&["-C", worktree.to_str().unwrap(), "rev-parse", "HEAD"]),
        branch_head
    );
    assert_eq!(
        repo.git_output(&["worktree", "list", "--porcelain"]),
        worktrees_before
    );
    let stderr = String::from_utf8_lossy(&removal.stderr);
    assert!(!stderr.contains("Discarding"));
    assert!(!stderr.contains("discarding"));
    assert!(!stderr.contains("Removing later-worktree"));
}

/// A failed branch mutation is reported once after removal, with teardown hooks
/// still running. Branch-only failures must not claim a checkout was removed.
#[rstest]
#[case::foreground(true, true)]
#[case::background(false, true)]
#[case::branch_only(true, false)]
fn test_remove_branch_deletion_failure_context(
    mut repo: TestRepo,
    #[case] foreground: bool,
    #[case] with_worktree: bool,
) {
    repo.write_project_config("post-remove = 'printf complete > removed-marker'");
    repo.commit("Add post-remove hook");
    let worktree = if with_worktree {
        Some(repo.add_worktree("feature"))
    } else {
        repo.create_branch("feature");
        None
    };
    fs::write(
        repo.root_path().join(".git/refs/heads/feature.lock"),
        "another writer",
    )
    .unwrap();
    let mut command = repo.wt_command();
    command.args(["remove", "feature", "--yes"]);
    if foreground {
        command.arg("--foreground");
    }
    let output = command.output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    let plain = stderr.ansi_strip();
    assert_eq!(output.status.code(), Some(5), "{plain}");
    assert_eq!(
        plain.contains("Worktree removed @"),
        with_worktree,
        "{plain}"
    );
    assert_eq!(
        plain.matches("failed to delete branch").count()
            + plain.matches("Failed to delete branch").count(),
        1,
        "{plain}"
    );
    assert_eq!(plain.matches("cannot lock ref").count(), 1, "{plain}");
    assert!(!repo.git_output(&["branch", "--list", "feature"]).is_empty());
    if let Some(worktree) = worktree {
        assert!(!worktree.exists());
        crate::common::wait_for_file_content(&repo.root_path().join("removed-marker"));
        assert_eq!(
            fs::read_to_string(repo.root_path().join("removed-marker")).unwrap(),
            "complete"
        );
    }
}

/// The child uses the invoking checkout's target and retains a moved tip,
/// even when the replacement commit is integrated into that target. A branch
/// already deleted is not reported as moved.
#[test]
fn test_detached_delete_child_captured_target_and_tip() {
    let mut repo = TestRepo::with_initial_commit();
    let original = repo.git_output(&["rev-parse", "HEAD"]);
    let invoking = repo.add_worktree("invoking");
    repo.commit_in_worktree(&invoking, "new.txt", "new content", "new commit");
    let target = repo.git_output(&["rev-parse", "invoking"]);
    repo.run_git(&["branch", "feature", &target]);

    let run_child = |tip: &str| {
        repo.wt_command()
            .args([
                "_delete-branch-if-safe",
                "--branch=feature",
                &format!("--target={target}"),
                &format!("--expected-tip={tip}"),
            ])
            .output()
            .unwrap()
    };
    // The child runs from main, whose HEAD is behind the invoking target.
    let output = run_child(&target);
    assert!(output.status.success(), "{output:?}");
    assert_branch_exists(
        &repo,
        "feature",
        false,
        &String::from_utf8_lossy(&output.stderr),
    );
    // Once the branch is gone, a child has nothing to delete or report.
    let output = run_child(&target);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");

    repo.run_git(&["branch", "feature", &original]);
    repo.run_git(&["update-ref", "refs/heads/feature", &target, &original]);
    let output = run_child(&original);
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("moved during deletion"),
        "{output:?}"
    );
    assert_eq!(repo.git_output(&["rev-parse", "feature"]), target);
}

/// A detached fallback must preserve a new checkout even when its path looks
/// like a porcelain status field. Branches and checkout paths remain argv data.
#[cfg(unix)]
#[rstest]
fn test_detached_fallback_native_arguments_and_fresh_checkout(mut repo: TestRepo) {
    use shell_escape::unix::escape;

    let branch = "feature;touch${IFS}PWNED";
    let parent = repo.root_path().parent().unwrap().to_path_buf();
    let survivor = parent.join("survivor\nprunable");
    let removed = parent.join("checkout '$(touch PWNED)");
    let hook = format!(
        "git worktree add --force {} {}",
        escape(survivor.to_str().unwrap().into()),
        escape(branch.into()),
    );
    repo.write_project_config(&format!("pre-remove = {hook:?}"));
    repo.commit("Add config");
    repo.write_test_approvals(&format!(
        r#"[projects."../origin"]
approved-commands = [{hook:?}]
"#
    ));
    let removed = repo.add_worktree_at_path(branch, &removed);
    let staged_path = block_staged_rename(&repo, &removed);
    let output = repo
        .wt_command()
        .args(["remove", "--yes", branch])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    let log = crate::common::resolve_git_common_dir(repo.root_path())
        .join("wt/logs")
        .join(worktrunk::path::sanitize_for_filename(branch))
        .join("internal/remove.log");
    let completion = format!(
        "detached child retained the new checkout; log {} initially {:?}; blocker {}; foreground {output:?}",
        log.display(),
        fs::read_to_string(&log),
        staged_path.display(),
    );
    crate::common::wait_for(&completion, || {
        fs::read_to_string(&log).is_ok_and(|text| text.contains("checked out @"))
    });
    assert!(!removed.exists());
    assert_branch_exists(
        &repo,
        branch,
        true,
        &String::from_utf8_lossy(&output.stderr),
    );
    assert_not_orphaned(&repo, &survivor, "detached child completed");
    assert!(!repo.root_path().join("PWNED").exists());
    assert!(!parent.join("PWNED").exists());
    let _ = fs::remove_file(staged_path);
}

/// WORKTRUNK_FIRST_OUTPUT exits after validation, before approval and removal.
/// Used by time-to-first-output benchmarks.
#[rstest]
fn test_remove_first_output_exits_cleanly(mut repo: TestRepo) {
    let worktree = repo.add_worktree("feature-bench");

    let output = repo
        .wt_command()
        .args(["remove", "--yes"])
        .current_dir(&worktree)
        .env("WORKTRUNK_FIRST_OUTPUT", "1")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "WORKTRUNK_FIRST_OUTPUT should exit 0: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    assert!(worktree.exists());
}

/// `wt remove` with no argument, run from a worktree moved without
/// `git worktree repair`, refuses: `@` names the directory the user stands
/// in, not the branch's registration at its old path, which removing would
/// prune and leave this checkout with a dangling `.git` file.
#[rstest]
fn test_remove_no_argument_in_moved_worktree_refuses(mut repo: TestRepo) {
    let worktree_path = repo.add_worktree("feature");
    let moved = worktree_path.with_file_name("moved-feature");
    fs::rename(&worktree_path, &moved).unwrap();

    let mut cmd = repo.wt_command();
    cmd.args(["remove", "--foreground", "--yes"])
        .current_dir(&moved);
    let output = cmd.output().unwrap();
    assert!(
        !output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let status = repo
        .git_command()
        .args(["status", "--porcelain"])
        .current_dir(&moved)
        .run()
        .unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
}

/// A failed destructive Git command reports the checkout and entries that
/// survive it. A registration lock reaches Git's actual removal failure.
#[rstest]
fn test_remove_worktree_git_failure_preserves_context(mut repo: TestRepo) {
    use worktrunk::git::{GitError, Repository};

    let path = repo.add_worktree("locked-worktree");
    repo.run_git(&["worktree", "lock", path.to_str().unwrap()]);
    fs::create_dir(path.join("remaining-directory")).unwrap();
    fs::write(path.join("remaining-file"), "surviving data").unwrap();
    let repository = Repository::at(repo.root_path()).unwrap();
    let error = repository.remove_worktree(&path, true).unwrap_err();

    let Some(GitError::WorktreeRemovalFailed {
        branch,
        path: failed_path,
        remaining_entries: Some(entries),
        ..
    }) = error.downcast_ref::<GitError>()
    else {
        panic!("expected contextual removal failure: {error:?}");
    };
    assert_eq!(branch, "locked-worktree");
    assert_eq!(failed_path, &path);
    assert!(entries.iter().any(|entry| entry == "remaining-directory/"));
    assert!(entries.iter().any(|entry| entry == "remaining-file"));
    assert!(entries.windows(2).all(|entries| entries[0] <= entries[1]));
    assert_eq!(
        fs::read_to_string(path.join("remaining-file")).unwrap(),
        "surviving data"
    );
    assert!(path.join(".git").exists());
    assert!(
        repository
            .branch("locked-worktree")
            .exists_locally()
            .unwrap()
    );
}

/// A default branch renamed after `worktrunk.default-branch` cached the old
/// name: the integration check behind branch deletion names the stale cache
/// and how to reset it instead of passing through git's `Needed a single
/// revision`. The branch is kept either way, and a background removal doesn't
/// first predict that it is unmerged.
#[rstest]
fn test_remove_with_stale_default_branch_cache(
    mut repo: TestRepo,
    #[values(true, false)] foreground: bool,
) {
    let worktree_path = repo.add_worktree("feature");
    repo.run_git(&["config", "worktrunk.default-branch", "main"]);
    repo.run_git(&["branch", "-m", "main", "next"]);

    let args: &[&str] = if foreground {
        &["feature", "--foreground"]
    } else {
        &["feature"]
    };
    let output = make_snapshot_cmd(&repo, "remove", args, None)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("Default branch main does not exist locally")
            && stderr.contains("wt config state default-branch clear")
            && !stderr.contains("Needed a single revision")
            && !stderr.contains("unmerged"),
        "{stderr}"
    );
    assert!(!worktree_path.exists());
    repo.run_git(&["rev-parse", "--verify", "refs/heads/feature"]);
}

/// Without a worktree, the same stale cache stops the removal before it
/// reports the branch as unmerged.
#[rstest]
fn test_remove_branch_only_with_stale_default_branch_cache(repo: TestRepo) {
    repo.run_git(&["branch", "feature"]);
    repo.run_git(&["config", "worktrunk.default-branch", "main"]);
    repo.run_git(&["branch", "-m", "main", "next"]);

    let output = make_snapshot_cmd(&repo, "remove", &["feature"], None)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr)
        .ansi_strip()
        .into_owned();
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("Default branch main does not exist locally")
            && stderr.contains("wt config state default-branch clear")
            && !stderr.contains("unmerged"),
        "{stderr}"
    );
    repo.run_git(&["rev-parse", "--verify", "refs/heads/feature"]);

    // Force deletion checks no integration, so the stale cache doesn't block it.
    let output = make_snapshot_cmd(&repo, "remove", &["-D", "feature"], None)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let branches = repo.git_output(&["branch", "--list", "feature"]);
    assert!(branches.trim().is_empty(), "{branches}");
}

/// Git can exit 0 from `git worktree remove` after unregistering the worktree
/// yet leave its directory on disk: Git for Windows keeps a junction it finds
/// inside and skips the parent's `rmdir` (git-for-windows/git#6638). The
/// fallback path then reports the removal as failed, lists what is left, and
/// keeps the branch. A stand-in `git` recreates the directory after the real
/// removal to reproduce that outcome on any platform with `sh`.
#[cfg(unix)]
#[rstest]
fn test_remove_foreground_reports_directory_left_after_git_success(mut repo: TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let worktree_path = repo.add_worktree("feature");
    let blocker = block_staged_rename(&repo, &worktree_path);

    let bin = worktrunk::testing::tempdir().unwrap();
    let real_git = which::which("git").unwrap();
    let script = format!(
        r#"#!/bin/sh
"{real_git}" "$@"
status=$?
removing=
for arg in "$@"; do
  case "$removing:$arg" in
    :worktree) removing=worktree ;;
    worktree:remove) removing=remove ;;
  esac
  last=$arg
done
if [ "$status" -eq 0 ] && [ "$removing" = remove ]; then
  mkdir -p "$last/.dotnet"
fi
exit $status
"#,
        real_git = real_git.display()
    );
    let git = bin.path().join("git");
    fs::write(&git, script).unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin.path().to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    let settings = setup_snapshot_settings(&repo);
    settings.bind(|| {
        let mut cmd = make_snapshot_cmd(&repo, "remove", &["feature", "--foreground"], None);
        cmd.env("PATH", &path);
        assert_cmd_snapshot!(cmd);
    });

    assert!(worktree_path.join(".dotnet").is_dir());
    let list = repo.git_output(&["worktree", "list", "--porcelain"]);
    assert!(!list.contains("refs/heads/feature\n"), "worktrees:\n{list}");
    let branches = repo.git_output(&["branch", "--list", "feature"]);
    assert!(
        !branches.trim().is_empty(),
        "the branch should stay when the directory is left behind"
    );
    let _ = fs::remove_file(blocker);
}
