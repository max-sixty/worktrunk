//! Integration tests for `wt step tether`.
//!
//! `tether` runs a command in its own process group and tears the whole group
//! down (a) when its worktree is removed and (b) when the command exits on its
//! own. The supervised snippet records its process-group id (the leader's pid,
//! since `tether` puts the child in a new group) and backgrounds a second
//! sleep, so the assertions prove the whole group dies, including the
//! reparented sidecar a parent-walk would miss. The process-group tests are
//! Unix-only.

#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::process::{Child, Stdio};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use crate::common::wait_for_file_content;
use crate::common::{TestRepo, repo};
#[cfg(unix)]
use nix::{errno::Errno, sys::signal::kill, unistd::Pid};
use rstest::rstest;

/// True while any process in group `pgid` still exists. `kill(-pgid, 0)` is the
/// portable group-liveness probe: `ESRCH` once the group is empty.
#[cfg(unix)]
fn group_alive(pgid: i32) -> bool {
    !matches!(kill(Pid::from_raw(-pgid), None), Err(Errno::ESRCH))
}

/// Poll `cond` with a generous cap and fast interval (per tests/AGENTS.md:
/// long timeout for slow CI, fast polling so it returns immediately when the
/// event has happened). Unlike `wait_for`, a timeout returns `false` rather
/// than panicking, so callers kill the supervised sleeps before asserting.
#[cfg(unix)]
fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    cond()
}

/// Spawn `wt step tether` supervising a snippet that records its pgid to
/// `pidfile`, backgrounds a sidecar sleep, then blocks. Returns the child
/// handle and the pgid once recorded.
#[cfg(unix)]
fn spawn_tether(repo: &TestRepo, cwd: &Path, pidfile: &Path, tail: &str) -> (Child, i32) {
    let snippet = format!(
        "printf %s \"$$\" > \"{}\"; sleep 600 & {tail}",
        pidfile.display()
    );
    let child = repo
        .wt_command()
        .args(["step", "tether", "--", "sh", "-c", &snippet])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn wt step tether");

    wait_for_file_content(pidfile);
    let pgid: i32 = std::fs::read_to_string(pidfile)
        .unwrap()
        .trim()
        .parse()
        .expect("pgid in pidfile");
    (child, pgid)
}

/// Both ways a worktree disappears tear the whole group down: outright
/// deletion (`rm -rf` / `git worktree remove`) and rename into trash
/// (worktrunk's own removal). A server that is still running can write to its
/// old absolute path right after the rename, as Vite does with its `.vite`
/// cache, and a script can add the worktree again there, so a directory that is
/// back at the path is not the one the server runs in. The supervisor's poll
/// sees all four.
#[cfg(unix)]
#[rstest]
fn test_tether_kills_process_group_when_worktree_removed(mut repo: TestRepo) {
    for mechanism in ["delete", "rename", "rename-recreate", "add-again"] {
        let worktree = repo.add_worktree(&format!("server-{mechanism}"));
        let pidfile = repo.home_path().join(format!("tether-{mechanism}.pgid"));

        let (mut child, pgid) = spawn_tether(&repo, &worktree, &pidfile, "exec sleep 600");
        assert!(
            group_alive(pgid),
            "[{mechanism}] supervised group should be alive before removal"
        );

        match mechanism {
            "delete" => std::fs::remove_dir_all(&worktree).unwrap(),
            "rename" => std::fs::rename(&worktree, repo.home_path().join("trash")).unwrap(),
            "rename-recreate" => {
                std::fs::rename(&worktree, repo.home_path().join("trash")).unwrap();
                std::fs::create_dir_all(worktree.join(".vite")).unwrap();
            }
            "add-again" => {
                let path = worktree.to_str().unwrap();
                repo.run_git(&["worktree", "remove", "--force", path]);
                repo.run_git(&["worktree", "add", path, "server-add-again"]);
            }
            _ => unreachable!(),
        }

        let group_gone = wait_until(|| !group_alive(pgid));
        let supervisor_exited = wait_until(|| child.try_wait().unwrap().is_some());

        // Clean up before asserting so a failure can't leak the sleeps.
        let _ = kill(Pid::from_raw(-pgid), nix::sys::signal::Signal::SIGKILL);
        let _ = child.kill();
        let status = child.wait().expect("wait for tether supervisor");
        let _ = std::fs::remove_dir_all(repo.home_path().join("trash"));

        assert!(
            group_gone,
            "[{mechanism}] removing the worktree must kill the whole process group"
        );
        assert!(
            supervisor_exited,
            "[{mechanism}] the tether supervisor must exit after teardown"
        );
        assert!(
            status.success(),
            "[{mechanism}] teardown on worktree removal is not a failure: {status:?}"
        );
    }
}

/// When the supervised command exits on its own, the supervisor sweeps the
/// group (so the backgrounded sidecar dies too) and then exits.
#[cfg(unix)]
#[rstest]
fn test_tether_kills_process_group_when_command_exits(repo: TestRepo) {
    let pidfile = repo.home_path().join("tether-selfexit.pgid");
    // Foreground `true` exits immediately; the sidecar `sleep 600` would
    // outlive it without the group sweep.
    let (mut child, pgid) = spawn_tether(&repo, repo.path(), &pidfile, "true");

    let group_gone = wait_until(|| !group_alive(pgid));
    let supervisor_exited = wait_until(|| child.try_wait().unwrap().is_some());

    let _ = kill(Pid::from_raw(-pgid), nix::sys::signal::Signal::SIGKILL);
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        group_gone,
        "command self-exit must sweep the whole group, including the sidecar"
    );
    assert!(
        supervisor_exited,
        "the tether supervisor must exit after the command exits"
    );
}

/// A terminal Ctrl-C reaches the supervisor's foreground group, while the
/// supervised command is in a separate group. The supervisor must still reap
/// that command before it exits.
#[cfg(unix)]
#[rstest]
fn test_tether_kills_process_group_when_interrupted(repo: TestRepo) {
    use std::os::unix::process::{CommandExt, ExitStatusExt};

    let pidfile = repo.home_path().join("tether-interrupted.pgid");
    let snippet = format!(
        "printf %s \"$$\" > \"{}\"; exec sleep 600",
        pidfile.display()
    );
    let mut command = repo.wt_command();
    command
        .args(["step", "tether", "--", "sh", "-c", &snippet])
        .current_dir(repo.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut supervisor = command.spawn().expect("spawn wt step tether");
    wait_for_file_content(&pidfile);
    let pgid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .expect("supervised command PID");
    assert_ne!(supervisor.id() as i32, pgid);
    assert!(
        group_alive(pgid),
        "supervised group should be alive before Ctrl-C"
    );

    kill(
        Pid::from_raw(-(supervisor.id() as i32)),
        nix::sys::signal::Signal::SIGINT,
    )
    .expect("signal the supervisor's foreground group");
    let supervisor_exited = wait_until(|| supervisor.try_wait().unwrap().is_some());
    let group_gone = wait_until(|| !group_alive(pgid));

    // Clean up before asserting so a failure cannot leak the sleep.
    let _ = kill(Pid::from_raw(-pgid), nix::sys::signal::Signal::SIGKILL);
    let _ = supervisor.kill();
    let output = supervisor
        .wait_with_output()
        .expect("wait for tether supervisor");

    assert!(supervisor_exited, "the supervisor should exit after Ctrl-C");
    assert!(group_gone, "Ctrl-C must kill the supervised process group");
    // Cancellation exits as interrupted, without reporting the child's
    // termination as a failure.
    assert_eq!(output.status.signal(), Some(2), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

/// The global `-C <dir>` flag runs the tethered command in that directory —
/// the canonical way to start a server from a subdirectory (Astro in `docs/`,
/// a dev server in `frontend/`) given the command runs directly with no shell
/// to `cd`. The reaper still watches the launch cwd, not `-C`.
#[cfg(unix)]
#[rstest]
fn test_tether_runs_command_in_working_dir(repo: TestRepo) {
    let subdir = repo.path().join("subdir");
    std::fs::create_dir(&subdir).unwrap();
    let cwdfile = repo.home_path().join("tether-cwd.txt");

    // The command writes its cwd and exits; the supervisor then sweeps the
    // group and returns, so `status()` completes with nothing left running.
    let status = repo
        .wt_command()
        .args([
            "-C",
            subdir.to_str().unwrap(),
            "step",
            "tether",
            "--",
            "sh",
            "-c",
            &format!("pwd -P > \"{}\"", cwdfile.display()),
        ])
        .current_dir(repo.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run wt step tether -C");
    assert!(
        status.success(),
        "tether should exit 0 on command self-exit"
    );

    let recorded =
        std::fs::read_to_string(&cwdfile).expect("tethered command should record its cwd");
    assert_eq!(
        std::fs::canonicalize(recorded.trim()).unwrap(),
        std::fs::canonicalize(&subdir).unwrap(),
        "the tethered command must run in the -C directory"
    );
}

#[cfg(unix)]
#[rstest]
fn test_tether_propagates_command_exit_status(repo: TestRepo) {
    let status = repo
        .wt_command()
        .args(["step", "tether", "--", "sh", "-c", "exit 7"])
        .current_dir(repo.path())
        .status()
        .expect("run wt step tether");

    assert_eq!(status.code(), Some(7));
}

/// A bare program name reaches a Windows batch launcher, as `npm` reaches
/// the `npm.cmd` Node installs: `wt step tether -- npm run dev` is the
/// documented dev-server recipe.
#[cfg(windows)]
#[rstest]
fn test_tether_runs_batch_launcher(repo: TestRepo) {
    let bin = repo.home_path().join("tether-bin");
    std::fs::create_dir(&bin).unwrap();
    let marker = repo.home_path().join("tether-launcher-ran.txt");
    std::fs::write(
        bin.join("wt-tether-launcher.cmd"),
        format!("@echo ran> \"{}\"\r\n", marker.display()),
    )
    .unwrap();
    let mut cmd = repo.wt_command();
    crate::common::prepend_path(&mut cmd, &bin);
    let status = cmd
        .args(["step", "tether", "--", "wt-tether-launcher"])
        .current_dir(repo.path())
        .status()
        .expect("run wt step tether");

    assert!(status.success(), "{status:?}");
    assert!(marker.exists(), "the batch launcher did not run");
}
