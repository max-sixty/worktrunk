// Many helper functions are conditionally used based on platform (#[cfg(not(windows))]).
// Allow dead_code at the module level to avoid warnings for platform-specific helpers.
#![allow(dead_code)]

// Re-export from worktrunk::testing so integration tests can keep using
// `crate::common::TestRepo`, `crate::common::wt_bin`, etc.
pub use worktrunk::testing::mock_commands;
pub use worktrunk::testing::*;

pub mod list_snapshots;
pub mod source_scan;
// Progressive output tests use PTY and are Unix-only for now
#[cfg(unix)]
pub mod progressive_output;
// PTY execution helpers - cross-platform (uses portable_pty with ConPTY on Windows)
#[cfg(feature = "shell-integration-tests")]
pub mod pty;
// Shell integration tests - cross-platform with PTY support
#[cfg(feature = "shell-integration-tests")]
pub mod shell;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use worktrunk::path::to_posix_path;

// =============================================================================
// Signal handling (for PTY tests)
// =============================================================================

#[cfg(unix)]
pub const FOREGROUND_TRACE_FILTER: &str = "worktrunk::wt_trace=debug,worktrunk::trace::emit=debug";

/// Shell wait loop for a hook or alias fixture that a test interrupts with
/// Ctrl-C, so its `trap ... INT` runs promptly under both `/bin/sh`
/// implementations: dash on Linux, bash 3.2 on macOS.
///
/// Both shells defer SIGINT while waiting on a foreground child, so a
/// foreground `sleep 30` holds the trap until it exits, and `while :; do sleep
/// 0.1; done` can drop the key when it lands after the shell forks the next
/// `sleep` and before the trap check (#4748). Waiting on a background `sleep`
/// lets SIGINT interrupt the `wait` builtin, which runs the trap. bash 3.2 can
/// still hold a trap pending until an in-progress `wait` returns when the key
/// lands just before `wait` starts, so each wait lasts only `interval`, and a
/// pending trap runs within one step. One keypress still stops the child.
#[cfg(unix)]
pub fn sigint_observable_wait(interval: &str) -> String {
    format!("while :; do sleep {interval} & wait $!; done")
}

/// [`sigint_observable_wait`] limited to `steps` intervals, for a fixture that
/// must still run what follows the wait when no key arrives.
#[cfg(unix)]
pub fn sigint_observable_wait_bounded(interval: &str, steps: u32) -> String {
    format!("i=0; while [ $i -lt {steps} ]; do sleep {interval} & wait $!; i=$((i+1)); done")
}

/// Child readiness may precede the parent's spawn return. Caught-signal tests
/// wait for wt to commit admission before delivering ordinary terminal input.
#[cfg(unix)]
pub fn wait_for_foreground_admission(repo: &TestRepo, children: &[i32]) {
    let trace = resolve_git_common_dir(repo.root_path()).join("wt/logs/trace.jsonl");
    let admissions: Vec<_> = children
        .iter()
        .map(|pid| format!("Foreground admitted:{pid}"))
        .collect();
    wait_for("foreground child admission", || {
        std::fs::read_to_string(&trace).is_ok_and(|records| {
            let events = worktrunk::trace::parse_lines(&records);
            admissions.iter().all(|admission| {
                events.iter().any(|entry| {
                    matches!(&entry.kind, worktrunk::trace::TraceEntryKind::Instant { name } if name == admission)
                })
            })
        })
    });
}

/// wt running as a native job in a process group of its own, so a group signal
/// reaches wt and its children as a terminal key would, but not the test runner.
/// Signal fixtures synchronize through files and avoid background descendants.
/// An owned, unreaped keeper reserves the native group for scoped cleanup.
#[cfg(unix)]
pub struct SignalJob {
    child: Option<std::process::Child>,
    keeper: std::process::Child,
    pub release: std::path::PathBuf,
    trace: std::path::PathBuf,
}

#[cfg(unix)]
impl SignalJob {
    pub fn spawn(repo: &TestRepo, args: &[&str], stderr: std::process::Stdio) -> Self {
        let mut command = repo.wt_command();
        command
            .args(args)
            .current_dir(repo.root_path())
            .stdout(std::process::Stdio::null())
            .stderr(stderr);
        Self::spawn_command(repo, command, repo.root_path().join("release"))
    }

    /// Run a caller-built wt command, such as one with a PATH wrapper, as the
    /// job. Dropping the job writes `release`, so a fixture barrier outside
    /// the group opens even when an assertion fails first.
    pub fn spawn_command(
        repo: &TestRepo,
        mut command: std::process::Command,
        release: std::path::PathBuf,
    ) -> Self {
        use std::os::unix::process::CommandExt;
        // This owned, unreaped child reserves the caller group's numeric ID
        // even after wt finishes or a group interrupt kills the keeper.
        let keeper = std::process::Command::new("sleep")
            .arg("300")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut job = Self {
            child: None,
            keeper,
            release,
            trace: resolve_git_common_dir(repo.root_path()).join("wt/logs/trace.jsonl"),
        };
        command
            .env("RUST_LOG", crate::common::FOREGROUND_TRACE_FILTER)
            .process_group(job.group().as_raw());
        job.child = Some(command.spawn().unwrap());
        job
    }

    pub fn pid(&self) -> nix::unistd::Pid {
        nix::unistd::Pid::from_raw(self.child.as_ref().unwrap().id() as i32)
    }

    pub fn group(&self) -> nix::unistd::Pid {
        nix::unistd::Pid::from_raw(self.keeper.id() as i32)
    }

    pub fn running(&mut self) -> bool {
        self.child.as_mut().unwrap().try_wait().unwrap().is_none()
    }

    pub fn release(&self) {
        std::fs::write(&self.release, "release").unwrap();
    }

    /// Press Ctrl-C once wt has admitted the child that wrote its PID to
    /// `pid_file`, so wt receives the key while that child runs, not during startup.
    /// Needs `-vv` among the spawn arguments for the admission trace.
    pub fn interrupt_admitted_child(&self, repo: &TestRepo, pid_file: &Path) {
        wait_for_file_content(pid_file);
        let pid: i32 = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        wait_for_foreground_admission(repo, &[pid]);
        nix::sys::signal::killpg(self.group(), nix::sys::signal::Signal::SIGINT).unwrap();
    }

    /// Wait for wt, then collect what its piped streams captured.
    pub fn output(mut self) -> std::process::Output {
        self.wait();
        self.child.take().unwrap().wait_with_output().unwrap()
    }

    pub fn wait(&mut self) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                return status;
            }
            if std::time::Instant::now() >= deadline {
                panic!("wt did not finish\n{}", self.hang_report());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// What a hang leaves behind: the job's live processes, which show whether
    /// wt or its child is still running, and wt's foreground trace instants
    /// (present with `-vv`), which show whether wt received the signal.
    fn hang_report(&self) -> String {
        let group = self.group().as_raw().to_string();
        let processes = std::process::Command::new("ps")
            .args(["-A", "-o", "pid=,ppid=,pgid=,stat=,comm="])
            .output()
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .filter(|line| line.split_whitespace().nth(2) == Some(group.as_str()))
                    .map(|line| format!("{line}\n"))
                    .collect::<String>()
            })
            .unwrap_or_else(|error| format!("ps failed: {error}\n"));
        let instants = std::fs::read_to_string(&self.trace).map_or_else(
            |error| format!("no trace: {error}\n"),
            |records| {
                worktrunk::trace::parse_lines(&records)
                    .iter()
                    .filter_map(|entry| match &entry.kind {
                        worktrunk::trace::TraceEntryKind::Instant { name }
                            if name.starts_with("Foreground") =>
                        {
                            Some(format!("{name}\n"))
                        }
                        _ => None,
                    })
                    .collect()
            },
        );
        format!(
            "wt pid {}; job processes (pid ppid pgid stat comm):\n{processes}foreground trace:\n{instants}",
            self.pid()
        )
    }
}

#[cfg(unix)]
impl Drop for SignalJob {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.release, "release");
        // No wait for the keeper precedes this signal. Its reserved PID pins
        // the group's identity, independently of wt's cached wait status.
        let _ = nix::sys::signal::killpg(self.group(), nix::sys::signal::Signal::SIGKILL);
        if let Some(child) = &mut self.child {
            let _ = child.wait();
        }
        let _ = self.keeper.wait();
    }
}

/// Block SIGTTIN and SIGTTOU signals to prevent test processes from being
/// stopped when PTY operations interact with terminal control in background
/// process groups.
///
/// This is needed when running tests in environments like Codex where the test
/// process may be in the background process group of a controlling terminal.
/// PTY operations (via `portable_pty`) can trigger these signals, causing the
/// process to be stopped rather than continuing execution.
///
/// Signal masks are per-thread, so this must be called on each thread that
/// performs PTY operations. It's idempotent within a thread (safe to call
/// multiple times on the same thread).
///
/// PTY tests get this through `native_pty_system` (and `open_pty`, which calls
/// it) rather than calling it directly.
#[cfg(unix)]
pub fn ignore_tty_signals() {
    use std::cell::Cell;
    thread_local! {
        static TTY_SIGNALS_BLOCKED: Cell<bool> = const { Cell::new(false) };
    }
    TTY_SIGNALS_BLOCKED.with(|blocked| {
        if blocked.get() {
            return;
        }
        use nix::sys::signal::{SigSet, SigmaskHow, Signal, pthread_sigmask};
        let mut mask = SigSet::empty();
        mask.add(Signal::SIGTTIN);
        mask.add(Signal::SIGTTOU);
        // Block these signals in the current thread's signal mask.
        // Fail fast if this doesn't work - silent failure would cause flaky tests.
        pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&mask), None)
            .expect("failed to block SIGTTIN/SIGTTOU signals");
        blocked.set(true);
    });
}

// =============================================================================
// rstest fixtures
// =============================================================================

/// Basic TestRepo fixture - creates a fresh git repository from the standard fixture.
///
/// Use with `#[rstest]` to inject a new repo into tests:
/// ```ignore
/// use rstest::rstest;
/// use crate::common::repo;
///
/// #[rstest]
/// fn test_something(repo: TestRepo) {
///     // repo is a fresh TestRepo
/// }
///
/// #[rstest]
/// fn test_mutating(mut repo: TestRepo) {
///     repo.add_worktree("feature");
/// }
/// ```
#[rstest::fixture]
pub fn repo() -> TestRepo {
    let repo = TestRepo::standard();
    // Bind insta snapshot filters for this test thread, leaking the guard:
    // rstest has no teardown, and the guard can't ride along in TestRepo
    // (insta is a dev-dependency, invisible to the lib crate defining
    // TestRepo; the guard is also !Send by design). Under nextest (process
    // per test) the leak ends with the process. Under libtest the binding
    // persists on the reused worker thread and bleeds into later tests on
    // it — so a test must never rely on settings it didn't bind itself,
    // and a missing redaction can be masked here but exposed under nextest.
    // `test_no_host_specific_paths_in_snapshots` (snapshot_formatting_guard)
    // enforces the observable invariant: no host-specific paths in committed
    // snapshots.
    let guard =
        setup_snapshot_settings_for_paths(repo.root_path(), &repo.worktrees).bind_to_scope();
    std::mem::forget(guard);
    repo
}

/// Temporary directory for use as fake home directory in tests.
///
/// Use this for tests that need to manipulate shell config files (~/.zshrc, ~/.bashrc, etc.)
/// or other home directory content. The directory is automatically cleaned up when dropped.
///
/// # Example
/// ```ignore
/// #[rstest]
/// fn test_shell_config(repo: TestRepo, temp_home: TempDir) {
///     let zshrc = temp_home.path().join(".zshrc");
///     fs::write(&zshrc, "# config").unwrap();
///     // test with temp_home as HOME
/// }
/// ```
#[rstest::fixture]
pub fn temp_home() -> TempDir {
    test_tempdir()
}

/// Set up push tracking so `branch.push_remote_url()` resolves a push
/// destination.
///
/// `%(push:remotename)` reads the `branch.<name>.{remote,merge}` config. The
/// remote-tracking ref that fetch/push would normally create is set up
/// alongside it, so the fixture matches a real clone.
pub fn setup_push_tracking(repo: &TestRepo, branch: &str, remote: &str) {
    repo.run_git(&["config", &format!("branch.{branch}.remote"), remote]);
    repo.run_git(&[
        "config",
        &format!("branch.{branch}.merge"),
        &format!("refs/heads/{branch}"),
    ]);
    repo.run_git(&[
        "update-ref",
        &format!("refs/remotes/{remote}/{branch}"),
        branch,
    ]);
}

/// Canonicalize a `temp_home` for use as a base when building paths that
/// production code will compare against the exported HOME.
///
/// `set_temp_home_env` exports HOME via `dunce::canonicalize`, so paths the
/// command later prints (e.g. the nushell vendor-autoload dir) only tilde-
/// shorten in `format_path_for_display` when they share that canonical prefix.
/// Two platform pitfalls make a bare `temp_home.path()` wrong:
///
/// - **macOS**: the temp dir lives under `/var`, a symlink to `/private/var`.
///   Canonicalizing resolves it to match the exported HOME, so the printed path
///   shortens to `~/...` instead of the full temp path.
/// - **Windows**: `std::fs::canonicalize` returns a `\\?\` verbatim path, where
///   the forward slashes in a later `.join("a/b/c")` are treated as literal
///   filename characters rather than separators — breaking both the file write
///   and `.exists()`. `dunce::canonicalize` returns an ordinary path.
pub fn canonical_temp_home(temp_home: &TempDir) -> std::path::PathBuf {
    dunce::canonicalize(temp_home.path()).unwrap()
}

/// Check out `branch` a second time at `<repo>.<suffix>`, the state only
/// `--force` can produce.
pub fn add_force_duplicate(repo: &TestRepo, branch: &str, suffix: &str) -> std::path::PathBuf {
    let dup = repo
        .root_path()
        .parent()
        .unwrap()
        .join(format!("repo.{suffix}"));
    repo.run_git(&["worktree", "add", "--force", dup.to_str().unwrap(), branch]);
    dup
}

/// Repo with remote tracking set up.
///
/// Builds on the `repo` fixture, adding a "remote" for the default branch.
/// Use `#[from(repo_with_remote)]` in rstest:
/// ```ignore
/// #[rstest]
/// fn test_push(#[from(repo_with_remote)] repo: TestRepo) {
///     // repo has remote tracking configured
/// }
/// ```
#[rstest::fixture]
pub fn repo_with_remote(mut repo: TestRepo) -> TestRepo {
    repo.setup_remote("main");
    repo
}

/// Repo with main worktree and a feature branch with one commit.
///
/// Builds on `repo`, adding a "feature" worktree with a
/// single commit. Access the feature worktree path via `repo.worktrees["feature"]`.
///
/// Use directly or with `#[from(repo_with_feature_worktree)]` in rstest:
/// ```ignore
/// #[rstest]
/// fn test_merge(mut repo_with_feature_worktree: TestRepo) {
///     let repo = &mut repo_with_feature_worktree;
///     let feature_wt = &repo.worktrees["feature"];
///     // feature has one commit, ready to merge
/// }
/// ```
#[rstest::fixture]
pub fn repo_with_feature_worktree(mut repo: TestRepo) -> TestRepo {
    repo.add_feature();
    repo
}

/// Repo with remote and a feature branch with one commit.
///
/// Combines `repo_with_remote` with a feature worktree setup.
/// Access the feature worktree path via `repo.worktrees["feature"]`.
///
/// Use for tests that need remote tracking AND a feature branch ready to merge/push.
/// ```ignore
/// #[rstest]
/// fn test_push(mut repo_with_remote_and_feature: TestRepo) {
///     let repo = &mut repo_with_remote_and_feature;
///     let feature_wt = &repo.worktrees["feature"];
///     // Has remote and feature with one commit
/// }
/// ```
#[rstest::fixture]
pub fn repo_with_remote_and_feature(mut repo_with_remote: TestRepo) -> TestRepo {
    // Primary is already on main - no separate worktree needed
    repo_with_remote.add_worktree_with_commit(
        "feature",
        "feature.txt",
        "feature content",
        "Add feature file",
    );
    repo_with_remote
}

/// Repo with primary worktree on a non-default branch and main in separate worktree.
///
/// Switches the primary worktree to "develop" branch, then creates a worktree
/// for the default branch (main). This tests scenarios where the user's primary
/// checkout is not on the default branch.
///
/// Use for merge/switch tests that need to verify behavior when primary != default.
/// ```ignore
/// #[rstest]
/// fn test_merge_primary_not_default(mut repo_with_alternate_primary: TestRepo) {
///     let repo = &mut repo_with_alternate_primary;
///     // Primary is on "develop", main is in repo.main-wt
///     let feature_wt = repo.add_worktree_with_commit("feature", ...);
/// }
/// ```
#[rstest::fixture]
pub fn repo_with_alternate_primary(repo: TestRepo) -> TestRepo {
    repo.switch_primary_to("develop");
    repo.add_main_worktree();
    repo
}

/// Repo with main worktree and a feature branch with two commits.
///
/// Builds on `repo`, adding a "feature" worktree with two
/// commits (file1.txt and file2.txt). Useful for testing squash merges.
/// Access the feature worktree path via `repo.worktrees["feature"]`.
///
/// ```ignore
/// #[rstest]
/// fn test_squash(mut repo_with_multi_commit_feature: TestRepo) {
///     let repo = &mut repo_with_multi_commit_feature;
///     let feature_wt = &repo.worktrees["feature"];
///     // feature has 2 commits, ready to squash-merge
/// }
/// ```
#[rstest::fixture]
pub fn repo_with_multi_commit_feature(mut repo: TestRepo) -> TestRepo {
    let feature_wt = repo.add_worktree("feature");
    repo.commit_in_worktree(&feature_wt, "file1.txt", "content 1", "feat: add file 1");
    repo.commit_in_worktree(&feature_wt, "file2.txt", "content 2", "feat: add file 2");
    repo
}

/// Merge test setup with a single commit on feature branch.
///
/// Creates a repo with:
/// - Primary worktree on main (unchanged)
/// - A feature worktree with one commit adding `feature.txt`
///
/// Returns `(repo, feature_worktree_path)`.
///
/// # Example
/// ```ignore
/// #[rstest]
/// fn test_merge(merge_scenario: (TestRepo, PathBuf)) {
///     let (repo, feature_wt) = merge_scenario;
///     // feature_wt has one commit ready to merge
/// }
/// ```
#[rstest::fixture]
pub fn merge_scenario(mut repo: TestRepo) -> (TestRepo, PathBuf) {
    let feature_wt = repo.add_feature();
    (repo, feature_wt)
}

// =============================================================================
// PTY functions
// =============================================================================

/// The activity marker `wt config state marker get` reports for the worktree
/// at `dir`, or `""` when none is set.
///
/// Asserts the command succeeded: an empty marker exits 0, so a failure would
/// otherwise read as an absent marker.
pub fn activity_marker(repo: &TestRepo, dir: &Path) -> String {
    let output = repo
        .wt_command()
        .args(["config", "state", "marker", "get"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "marker get failed: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

/// Returns a PTY system with platform-appropriate setup.
///
/// On Unix, this blocks SIGTTIN/SIGTTOU signals to prevent test processes from
/// being stopped when PTY operations interact with terminal control.
///
/// On Windows, this returns the native ConPTY system directly.
///
/// Use this instead of `portable_pty::native_pty_system()` directly to ensure
/// PTY tests work correctly across platforms.
pub fn native_pty_system() -> Box<dyn portable_pty::PtySystem> {
    #[cfg(unix)]
    ignore_tty_signals();
    portable_pty::native_pty_system()
}

/// Open a PTY pair with default size (48 rows x 200 cols).
///
/// Most PTY tests use this standard size. Returns the master/slave pair.
pub fn open_pty() -> portable_pty::PtyPair {
    open_pty_with_size(48, 200)
}

/// Open a PTY pair with specified size.
pub fn open_pty_with_size(rows: u16, cols: u16) -> portable_pty::PtyPair {
    let pair = native_pty_system()
        .openpty(portable_pty::PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    #[cfg(target_os = "macos")]
    let pair = portable_pty::PtyPair {
        slave: Box::new(SlaveClosedInBackground(Some(pair.slave))),
        master: pair.master,
    };
    pair
}

/// A PTY slave handle that closes on its own thread when dropped.
///
/// On macOS, closing the last slave handle while output is unread blocks for
/// 600ms waiting for a reader, then discards the output. When the child exits
/// before the test drops its handle, the test's close is the last one, and a
/// test blocked in it can't start reading (#5329).
#[cfg(target_os = "macos")]
struct SlaveClosedInBackground(Option<Box<dyn portable_pty::SlavePty + Send>>);

#[cfg(target_os = "macos")]
impl portable_pty::SlavePty for SlaveClosedInBackground {
    fn spawn_command(
        &self,
        cmd: portable_pty::CommandBuilder,
    ) -> anyhow::Result<Box<dyn portable_pty::Child + Send + Sync>> {
        self.0.as_ref().unwrap().spawn_command(cmd)
    }
}

#[cfg(target_os = "macos")]
impl Drop for SlaveClosedInBackground {
    fn drop(&mut self) {
        let slave = self.0.take();
        std::thread::spawn(move || drop(slave));
    }
}

/// Configure a PTY CommandBuilder with isolated environment for testing.
///
/// The PTY equivalent of `configure_cli_command()`, and the one place a PTY
/// child's isolation is set up:
/// 1. Clears all inherited environment variables
/// 2. Sets the minimal vars a shell or binary needs to run (HOME, PATH, and
///    the Windows equivalents)
/// 3. Applies the `STATIC_TEST_ENV_VARS` and `PTY_TEST_ENV_VARS` determinism
///    baselines
/// 4. Applies the hermetic git floor (`HERMETIC_TEST_GIT_ENV`) — a PTY child
///    never passes through the `Cmd` latch, and `HOME` here is the real one,
///    so without the floor every git a PTY script runs would resolve the
///    developer's `~/.gitconfig`
/// 5. Passes through LLVM coverage profiling vars so subprocess coverage works
///
/// It supplies no fixture paths, having no fixture to read them from; a caller
/// with one adds `TestRepo::test_env_vars()` on top, which carries the
/// baselines again at the same values. `HOME` points at the developer's real
/// home, since a shell needs a plausible one to start in — a caller that
/// wants the fixture's overrides it.
pub fn configure_pty_command(cmd: &mut portable_pty::CommandBuilder) {
    // Clear inherited environment for test isolation
    cmd.env_clear();

    for &(key, value) in worktrunk::testing::STATIC_TEST_ENV_VARS
        .iter()
        .chain(worktrunk::testing::PTY_TEST_ENV_VARS)
    {
        cmd.env(key, value);
    }
    cmd.env(
        "WORKTRUNK_TEST_EPOCH",
        worktrunk::testing::TEST_EPOCH.to_string(),
    );

    // The hermetic git floor, by hand: a PTY child is `env_clear`ed and never
    // passes through the `Cmd` latch, and HOME below is the developer's real
    // one — without the floor, every git a PTY script runs would resolve the
    // real `~/.gitconfig`.
    for (key, value) in worktrunk::shell_exec::HERMETIC_TEST_GIT_ENV {
        cmd.env(key, value);
    }

    // Minimal environment for shells/binaries to function
    let home_dir = home::home_dir().unwrap().to_string_lossy().to_string();
    cmd.env("HOME", &home_dir);
    cmd.env(
        "PATH",
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()),
    );

    // Windows-specific env vars required for processes to run
    #[cfg(windows)]
    {
        // USERPROFILE is Windows equivalent of HOME
        cmd.env("USERPROFILE", &home_dir);

        // SystemRoot is critical - many DLLs and system components need this
        if let Ok(val) = std::env::var("SystemRoot") {
            cmd.env("SystemRoot", &val);
            cmd.env("windir", &val); // Alias used by some programs
        }

        // SystemDrive (usually C:)
        if let Ok(val) = std::env::var("SystemDrive") {
            cmd.env("SystemDrive", val);
        }

        // TEMP/TMP directories
        if let Ok(val) = std::env::var("TEMP") {
            cmd.env("TEMP", &val);
            cmd.env("TMP", val);
        }

        // PATHEXT - `which` resolves `git` to `git.exe` through it, and
        // hooks find Git Bash from that `git`
        if let Ok(val) = std::env::var("PATHEXT") {
            cmd.env("PATHEXT", val);
        }

        // COMSPEC (cmd.exe path) - needed by some programs
        if let Ok(val) = std::env::var("COMSPEC") {
            cmd.env("COMSPEC", val);
        }

        // PSModulePath for PowerShell
        if let Ok(val) = std::env::var("PSModulePath") {
            cmd.env("PSModulePath", val);
        }
    }

    // Pass through LLVM coverage profiling environment for subprocess coverage.
    // Without this, spawned binaries can't write coverage data.
    pass_coverage_env_to_pty_cmd(cmd);
}

/// Build a minimal PATH that keeps the test process's Git while excluding
/// user-installed tools such as `wt`, `claude`, and `codex`.
#[cfg(unix)]
pub fn setup_minimal_path_with_git(bin_dir: &Path) -> String {
    std::fs::create_dir_all(bin_dir).unwrap();
    let git = which::which("git").expect("git must be installed to run tests");
    std::os::unix::fs::symlink(git, bin_dir.join("git")).unwrap();
    format!("{}:/usr/bin:/bin", bin_dir.display())
}

/// Pass through LLVM coverage profiling environment to a portable_pty::CommandBuilder.
///
/// PTY tests use `cmd.env_clear()` for isolation, which removes LLVM_PROFILE_FILE.
/// Without this, an instrumented child writes `default_*.profraw` into its cwd
/// (i.e. the repo root for tests that don't override it) instead of the path
/// `cargo llvm-cov` chose. The non-PTY equivalent lives inside
/// `worktrunk::testing::isolate_subprocess_env`; both paths share
/// [`worktrunk::testing::default_llvm_profile_file`] for the
/// inherit-or-temp-dir resolution.
///
/// [`configure_pty_command`] calls this, so a test that spawns `wt` through it
/// needs nothing further. It stays separate for the one spawn that isn't a wt
/// child at all — the ConPTY smoke test, which runs PowerShell against a
/// deliberately bare environment.
pub fn pass_coverage_env_to_pty_cmd(cmd: &mut portable_pty::CommandBuilder) {
    cmd.env(
        "LLVM_PROFILE_FILE",
        worktrunk::testing::default_llvm_profile_file(),
    );
    for key in worktrunk::testing::COVERAGE_ENV_VARS {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
}

/// Create a CommandBuilder for running a shell in PTY tests.
///
/// [`configure_pty_command`] for the isolated environment, plus the
/// shell-specific parts on top:
/// - `bin_dir` prepended to PATH, for tests that shadow a binary with a mock
/// - Shell-specific env vars (ZDOTDIR for zsh)
/// - [`shell_no_rc_args`] so the shell reads no startup files
///
/// Returns a CommandBuilder ready for `.arg("-c")` and `.arg(&script)`.
#[cfg(unix)]
pub fn shell_command(
    shell: &str,
    bin_dir: Option<&std::path::Path>,
) -> portable_pty::CommandBuilder {
    let mut cmd = portable_pty::CommandBuilder::new(shell);
    configure_pty_command(&mut cmd);

    if let Some(dir) = bin_dir {
        let base = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
        cmd.env("PATH", path_with_first(dir, Some(&base)));
    }

    if shell == "zsh" {
        cmd.env("ZDOTDIR", "/dev/null");
    }
    cmd.args(shell_no_rc_args(shell));

    cmd
}

/// Flags that start `shell` without reading user or system startup files, so
/// the host's rc files can't change a test's environment or output.
///
/// Callers add mode flags such as `-i` or `-c` after these. zsh's `-f`
/// (`--no-rcs`) skips every startup file except `/etc/zshenv`, which zsh
/// always reads.
pub fn shell_no_rc_args(shell: &str) -> &'static [&'static str] {
    match shell {
        "bash" => &["--noprofile", "--norc"],
        "zsh" => &["-f"],
        "fish" => &["--no-config"],
        "nu" => &["--no-config-file"],
        "powershell" | "pwsh" => &["-NoProfile"],
        _ => panic!("no startup-file isolation flags known for shell {shell:?}"),
    }
}

/// Simulate Git invoking wt while retaining Git's own subcommand helpers.
pub fn configure_git_subcommand(cmd: &mut std::process::Command, repo: &TestRepo) {
    let output = repo
        .git_command()
        .args(["--exec-path"])
        .env_remove("GIT_EXEC_PATH")
        .run()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    cmd.env(
        "GIT_EXEC_PATH",
        String::from_utf8(output.stdout).unwrap().trim(),
    );
}

// =============================================================================
// Snapshot settings functions (insta)
// =============================================================================

/// Add standard env var redactions to insta settings
///
/// These redact volatile metadata captured by insta-cmd in the `info` block.
/// Called by all snapshot settings helpers for consistency.
pub fn add_standard_env_redactions(settings: &mut insta::Settings) {
    settings.add_redaction(".env.WORKTRUNK_CONFIG_PATH", "[TEST_CONFIG]");
    settings.add_redaction(".env.WORKTRUNK_SYSTEM_CONFIG_PATH", "[TEST_SYSTEM_CONFIG]");
    settings.add_redaction(
        ".env.WORKTRUNK_PROJECT_CONFIG_PATH",
        "[TEST_PROJECT_CONFIG]",
    );
    settings.add_redaction(".env.WORKTRUNK_APPROVALS_PATH", "[TEST_APPROVALS]");
    settings.add_redaction(".env.WORKTRUNK_DIRECTIVE_CD_FILE", "[DIRECTIVE_CD_FILE]");
    settings.add_redaction(
        ".env.WORKTRUNK_DIRECTIVE_EXEC_FILE",
        "[DIRECTIVE_EXEC_FILE]",
    );
    settings.add_redaction(".env.WORKTRUNK_DIRECTIVE_FILE", "[DIRECTIVE_FILE]");
    settings.add_redaction(".env.HOME", "[TEST_HOME]");
    // Windows: the `home` crate uses USERPROFILE for home_dir()
    settings.add_redaction(".env.USERPROFILE", "[TEST_HOME]");
    settings.add_redaction(".env.XDG_CONFIG_HOME", "[TEST_CONFIG_HOME]");
    // Windows: etcetera uses APPDATA for config_dir()
    settings.add_redaction(".env.APPDATA", "[TEST_CONFIG_HOME]");
    settings.add_redaction(".env.PATH", "[PATH]");
    settings.add_redaction(".env.GIT_EXEC_PATH", "[GIT_EXEC_PATH]");
    settings.add_redaction(".env.PWD", "[PWD]");
    // Mock commands directory (temp path for mock gh/glab binaries)
    settings.add_redaction(".env.WORKTRUNK_TEST_MOCK_CONFIG_DIR", "[TEST_MOCK_CONFIG]");
    settings.add_redaction(
        ".env.WORKTRUNK_TEST_MOCK_CALL_LOG_DIR",
        "[TEST_MOCK_CALL_LOG]",
    );
    // Nushell vendor-autoload override (temp path pinned by shell-integration tests)
    settings.add_redaction(
        ".env.WORKTRUNK_TEST_NU_VENDOR_AUTOLOAD_DIR",
        "[TEST_NU_VENDOR_AUTOLOAD]",
    );
    // OpenCode config directory (platform-independent override for tests)
    settings.add_redaction(".env.OPENCODE_CONFIG_DIR", "[TEST_OPENCODE_CONFIG]");
    // Claude Code config directory: `set_temp_home_env` pins it to the temp
    // home's `.claude` for hermeticity, so the value is a per-run temp path that
    // would leak (and fail the host-path guard) when regenerated under an
    // ambient CLAUDE_CONFIG_DIR. Redact it like its OpenCode sibling above.
    settings.add_redaction(".env.CLAUDE_CONFIG_DIR", "[TEST_CLAUDE_CONFIG]");
    // `wt config show --full` tests inject WORKTRUNK_TEST_LATEST_VERSION = the
    // current crate version (so the version-check line reads "Up to date"), which
    // would otherwise churn this `info` block on every release bump. Redact any
    // semver-shaped value to [VERSION]; the "error" sentinel test passes a
    // non-semver value and is left intact.
    settings.add_dynamic_redaction(".env.WORKTRUNK_TEST_LATEST_VERSION", |value, _path| {
        let is_semver = value.as_str().is_some_and(|s| {
            let mut parts = s.split('.');
            (0..3).all(|_| parts.next().is_some_and(|p| p.parse::<u32>().is_ok()))
                && parts.next().is_none()
        });
        if is_semver {
            insta::internals::Content::from("[VERSION]")
        } else {
            value
        }
    });

    // Redact cargo-llvm-cov env from snapshot info blocks. `LLVM_PROFILE_FILE`
    // is set on every test subprocess by `isolate_subprocess_env` (#2730) —
    // its `<temp_dir>/wt-test-profraw/cov-%m_%p.profraw` value is platform-
    // and host-specific and would leak into snapshots regenerated on any
    // other machine. CARGO_LLVM_COV* propagate by the same path under
    // `cargo llvm-cov`. `add_redaction` is the right hammer here:
    // `add_filter` substitutes only on the captured snapshot content, not
    // the YAML info/env block where these entries live.
    settings.add_redaction(".env.LLVM_PROFILE_FILE", "[LLVM_PROFILE_FILE]");
    settings.add_redaction(".env.CARGO_LLVM_COV", "[CARGO_LLVM_COV]");
    settings.add_redaction(
        ".env.CARGO_LLVM_COV_TARGET_DIR",
        "[CARGO_LLVM_COV_TARGET_DIR]",
    );
}

fn canonical_home_dir() -> Option<PathBuf> {
    home::home_dir().and_then(|path| canonicalize(&path).ok())
}

fn add_snapshot_path_prelude_filters(settings: &mut insta::Settings) {
    // Normalize project root path (for test fixtures)
    // This must come before repo path filter to avoid partial matches
    let project_root = std::env::var("CARGO_MANIFEST_DIR")
        .ok()
        .and_then(|path| canonicalize(std::path::Path::new(&path)).ok());
    if let Some(root) = project_root {
        let root_str = root.to_str().unwrap();
        // Raw (backslashes on Windows) and forward-slash forms. Worktrunk normalizes
        // paths for display (`invocation_path`, `to_slash_lossy`), so output can use
        // either form depending on the code path.
        settings.add_filter(&regex::escape(root_str), "[PROJECT_ROOT]");
        let root_str_normalized = root_str.replace('\\', "/");
        if root_str_normalized != root_str {
            settings.add_filter(&regex::escape(&root_str_normalized), "[PROJECT_ROOT]");
        }
    }

    // Normalize llvm-cov-target to target for coverage builds (cargo-llvm-cov)
    settings.add_filter(r"/target/llvm-cov-target/", "/target/");

    // Normalize cargo-affected's instrumented build dir to target/. cargo-affected
    // routes its instrumented build to target/affected/build/ to avoid invalidating
    // the project's normal target/ — see max-sixty/cargo-affected#12.
    settings.add_filter(r"/target/affected/build/", "/target/");

    // Normalize cross-target build dirs (target/<triple>/) to target/ when tests
    // run via `cargo nextest run --target <triple>` — used by the nightly
    // `release-target` matrix (musl, intel-darwin). Anchored on the vendor
    // field of a Rust target triple to avoid matching unrelated subdirs.
    settings.add_filter(
        r"/target/[a-z0-9_]+-(?:unknown|apple|pc|wasi)-[a-z0-9_-]+/",
        "/target/",
    );

    // Deliberately no global `\\` → `/` normalization here: it corrupts
    // intentional backslashes (JSON `\u001b` ANSI escapes, shell line
    // continuations) and worktrunk already emits forward-slash paths via
    // `path_slash`. If a test produces a raw Windows path, add a specific
    // filter for it in `add_repo_and_worktree_path_filters`.
}

fn add_repo_and_worktree_path_filters(
    settings: &mut insta::Settings,
    root: &Path,
    worktrees: &HashMap<String, PathBuf>,
) {
    // Normalize paths (canonicalize for macOS /var -> /private/var symlink)
    let root_canonical = canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let root_str = root_canonical.to_str().unwrap();
    let root_str_normalized = root_str.replace('\\', "/");
    // Raw backslash form (Windows) + forward-slash form (all platforms) + Git Bash POSIX form.
    // The forward-slash form also handles Unix since `root_str_normalized == root_str` there.
    settings.add_filter(&regex::escape(root_str), "_REPO_");
    settings.add_filter(&regex::escape(&root_str_normalized), "_REPO_");
    settings.add_filter(&regex::escape(&to_posix_path(root_str)), "_REPO_");

    // Filters rewrite snapshot *content* only; the structured `info` block
    // insta-cmd records is reachable solely via redactions. A test that
    // passes a repo path as a CLI argument (`wt -C <root> list`) would
    // otherwise bake the per-test temp path into the snapshot's `args:`
    // block. Mirror the body filters: root-prefixed args become `_REPO_…`.
    // No POSIX form here — args are built in-process from `root_path()`.
    let arg_prefixes = [root_str.to_string(), root_str_normalized.clone()];
    settings.add_dynamic_redaction(".args[]", move |value, _path| {
        if let Some(arg) = value.as_str() {
            for prefix in &arg_prefixes {
                if let Some(suffix) = arg.strip_prefix(prefix.as_str()) {
                    return insta::internals::Content::from(format!(
                        "_REPO_{}",
                        suffix.replace('\\', "/")
                    ));
                }
            }
        }
        value
    });

    // In tests, HOME is set to the temp directory containing the repo. Commands being tested
    // see HOME=temp_dir, so format_path_for_display() outputs ~/repo instead of the full path.
    // The repo is always at {temp_dir}/repo, so we hardcode ~/repo for the filter.
    // The optional suffix matches worktree paths like ~/repo.feature
    settings.add_filter(r"~/repo(\.[a-zA-Z0-9_-]+)?", "_REPO_$1");

    let home_dir = canonical_home_dir();

    // Also handle the case where the real home contains the temp directory (Windows/macOS)
    if let Some(home) = home_dir.as_ref()
        && let Ok(relative) = root_canonical.strip_prefix(home)
    {
        let tilde_path = format!("~/{}", relative.display()).replace('\\', "/");
        settings.add_filter(&regex::escape(&tilde_path), "_REPO_");
        let tilde_worktree_pattern = format!(r"{}(\.[a-zA-Z0-9_-]+)", regex::escape(&tilde_path));
        settings.add_filter(&tilde_worktree_pattern, "_REPO_$1");
    }

    for (name, path) in worktrees {
        let canonical = canonicalize(path).unwrap_or_else(|_| path.clone());
        let path_str = canonical.to_str().unwrap();
        let replacement = format!("_WORKTREE_{}_", name.to_uppercase().replace('-', "_"));
        let path_str_normalized = path_str.replace('\\', "/");
        // Raw backslash form (Windows), forward-slash form, and Git Bash POSIX form.
        settings.add_filter(&regex::escape(path_str), &replacement);
        settings.add_filter(&regex::escape(&path_str_normalized), &replacement);
        settings.add_filter(&regex::escape(&to_posix_path(path_str)), &replacement);

        if let Some(home) = home_dir.as_ref()
            && let Ok(relative) = canonical.strip_prefix(home)
        {
            let tilde_path = format!("~/{}", relative.display()).replace('\\', "/");
            settings.add_filter(&regex::escape(&tilde_path), &replacement);
        }
    }

    // Windows fallback: use a regex pattern to catch tilde-prefixed Windows temp paths.
    settings.add_filter(r"~/AppData/Local/Temp/\.tmp[^/]+/repo", "_REPO_");
    // Windows fallback for POSIX-style paths from Git Bash (used in hook template expansion).
    settings.add_filter(
        r"/[a-z]/Users/[^/]+/AppData/Local/Temp/\.tmp[^/]+/repo(\.[a-zA-Z0-9_/-]+)?",
        "_REPO_$1",
    );
}

fn add_placeholder_cleanup_filters(settings: &mut insta::Settings) {
    // Final cleanup: strip any remaining quotes around placeholders.
    settings.add_filter(
        r"'(?:\x1b\[[0-9;]*m)*(_(?:REPO|WORKTREE_[A-Z0-9_]+)_(?:\.[a-zA-Z0-9_.-]+)?(?:/[^']*)?)(?:\x1b\[[0-9;]*m)*'",
        "$1",
    );

    // Also strip quotes around bracket placeholders like [PROJECT_ID]
    settings.add_filter(
        r"'(?:\x1b\[[0-9;]*m)*(\[[A-Z_]+\])(?:\x1b\[[0-9;]*m)*'",
        "$1",
    );
    settings.add_filter(
        r"'(_(?:REPO|WORKTREE_[A-Z0-9_]+)_(?:\.[a-zA-Z0-9_-]+)?/[^']+)'",
        "$1",
    );
    settings.add_filter(r"(diff --git )a/(_(?:REPO|WORKTREE_[A-Z0-9_]+)_)", "$1a$2");
    settings.add_filter(r" b/(_(?:REPO|WORKTREE_[A-Z0-9_]+)_)", " b$1");
    settings.add_filter(r"(--- )a/(_(?:REPO|WORKTREE_[A-Z0-9_]+)_)", "$1a$2");
    settings.add_filter(r"(\+\+\+ )b/(_(?:REPO|WORKTREE_[A-Z0-9_]+)_)", "$1b$2");

    settings.add_filter(
        r"(\x1b\[1m)(_(?:REPO|WORKTREE_[A-Z0-9_]+)_/[^\s]+) b(_(?:REPO|WORKTREE_[A-Z0-9_]+)_/[^\s]+)",
        "$1diff --git a$2 b$3",
    );
    settings.add_filter(
        r"(\x1b\[0m) +--git a(_(?:REPO|WORKTREE_[A-Z0-9_]+)_/)",
        "$1 \x1b[1mdiff --git a$2",
    );
    settings.add_filter(r"(--- )(_(?:REPO|WORKTREE_[A-Z0-9_]+)_/)", "$1a$2");
    settings.add_filter(r"(\+\+\+ )(_(?:REPO|WORKTREE_[A-Z0-9_]+)_/)", "$1b$2");
    settings.add_filter(
        r"(\x1b\[1m)(_(?:REPO|WORKTREE_[A-Z0-9_]+)_/[^\x1b]+\.toml)(\x1b\[m)",
        "$1--- a$2$3",
    );
}

/// Match the parent path of a `test-*` config under the test tempdir, in
/// either the absolute (`/var/folders/.../.tmp.../`) or tilde
/// (`~/`, `~/.tmp.../`) form. `format_path_for_display` produces both shapes
/// — macOS keeps the absolute form (canonicalized HOME `/private/var/...`
/// doesn't prefix the uncanonicalized config path), Linux strips to a tilde
/// (HOME == tempdir, prefix matches).
pub(crate) const TEST_PATH_PREFIX: &str =
    r"'?(?:~(?:/\.tmp[^/\\']+)?|(?:[A-Z]:)?[/\\][^\s']+[/\\]\.tmp[^/\\']+)[/\\]";

fn add_temp_path_placeholder_filters(settings: &mut insta::Settings) {
    settings.add_filter(
        &format!(r"{TEST_PATH_PREFIX}test-config\.toml\.new'?"),
        "[TEST_CONFIG_NEW]",
    );
    settings.add_filter(
        &format!(r"{TEST_PATH_PREFIX}test-config\.toml'?"),
        "[TEST_CONFIG]",
    );
    settings.add_filter(
        &format!(r"{TEST_PATH_PREFIX}test-approvals\.toml'?"),
        "[TEST_APPROVALS]",
    );
}

/// Strip ANSI codes immediately wrapping a path-redaction placeholder so a
/// `<bold>{path}</>` source collapses to a clean `[PLACEHOLDER]` in snapshots.
///
/// Targeted: only placeholders that name a redacted path — not value
/// placeholders (`[VERSION]`, `[HASH]`, `[BUILD_MODE]`, `[BINARY_PATH]`) where
/// bold is meaningful styling we want to assert.
///
/// Insta filters apply in insertion order, so this must run *after* every
/// in-setup substitution that establishes one of these placeholders. Filters
/// added by tests on top of `setup_snapshot_settings*` are past this point —
/// they must consume ANSI inline via [`add_path_placeholder_filter`].
fn add_placeholder_ansi_strip_filter(settings: &mut insta::Settings) {
    settings.add_filter(
        r"(?:\x1b\[\d+m)+(\[(?:TEST_(?:CONFIG(?:_NEW)?|APPROVALS)|PROJECT_ID|TEMP(?:_HOME)?)\])(?:\x1b\[\d+m)+",
        "$1",
    );
}

/// Add a filter substituting `path_pattern` → `placeholder`, consuming any
/// ANSI codes immediately wrapping the path. Use this for test-specific path
/// redactions that need to survive a `<bold>` source — the late strip pass in
/// `setup_snapshot_settings*` runs before test-level filters get a chance.
pub fn add_path_placeholder_filter(
    settings: &mut insta::Settings,
    path_pattern: &str,
    placeholder: &str,
) {
    settings.add_filter(
        &format!(r"(?:\x1b\[\d+m)*{path_pattern}(?:\x1b\[\d+m)*"),
        placeholder,
    );
}

fn add_temp_home_filters(settings: &mut insta::Settings, temp_home: &Path) {
    // Get both the original path and the canonicalized path - they may differ on Windows
    // due to short path names (e.g., RUNNER~1 vs runneradmin) or other normalization.
    let temp_home_original = temp_home.to_string_lossy().replace('\\', "/");
    let temp_home_canonical = canonicalize(temp_home).unwrap_or_else(|_| temp_home.to_path_buf());
    let temp_home_str = temp_home_canonical.to_string_lossy().replace('\\', "/");

    if temp_home_str.contains(':') {
        settings.add_filter(
            &format!("'{}", regex::escape(&temp_home_str)),
            "'[TEMP_HOME]",
        );
        if temp_home_original != temp_home_str {
            settings.add_filter(
                &format!("'{}", regex::escape(&temp_home_original)),
                "'[TEMP_HOME]",
            );
        }
    }
    settings.add_filter(&regex::escape(&temp_home_str), "[TEMP_HOME]");
    if temp_home_original != temp_home_str {
        settings.add_filter(&regex::escape(&temp_home_original), "[TEMP_HOME]");
    }

    if temp_home_str.starts_with("/private/") {
        let without_private = &temp_home_str["/private".len()..];
        settings.add_filter(&regex::escape(without_private), "[TEMP_HOME]");
    }

    settings.add_filter(r"( )(?:\x1b\[[0-9;]*m)+('?)(\[TEMP_HOME\]/)", "$1$2$3");
    settings.add_filter(r"(\[TEMP_HOME\]/[^\x1b\s]+)(?:\x1b\[[0-9;]*m)+", "$1");
    settings.add_filter(r"'\[TEMP_HOME\](/[^']+)'", "[TEMP_HOME]$1");

    settings.add_filter(r"(diff --git )a/(\[TEMP_HOME\])", "$1a$2");
    settings.add_filter(r" b/(\[TEMP_HOME\])", " b$1");
    settings.add_filter(r"(--- )a/(\[TEMP_HOME\])", "$1a$2");
    settings.add_filter(r"(\+\+\+ )b/(\[TEMP_HOME\])", "$1b$2");

    settings.add_filter(
        r"(diff --git )(\[TEMP_HOME\]/[^\s]+) (\[TEMP_HOME\]/)",
        "$1a$2 b$3",
    );
    settings.add_filter(
        r"(\x1b\[1m)(\[TEMP_HOME\]/[^\s]+) b(\[TEMP_HOME\]/[^\s]+)",
        "$1diff --git a$2 b$3",
    );
    settings.add_filter(
        r"(\x1b\[0m) +--git a(\[TEMP_HOME\]/)",
        "$1 \x1b[1mdiff --git a$2",
    );
    settings.add_filter(r"(--- )a/(\[TEMP_HOME\]/)", "$1a$2");
    settings.add_filter(r"(--- )(\[TEMP_HOME\]/)", "$1a$2");
    settings.add_filter(r"(\+\+\+ )b/(\[TEMP_HOME\]/)", "$1b$2");
    settings.add_filter(r"(\+\+\+ )(\[TEMP_HOME\]/)", "$1b$2");
    settings.add_filter(
        r"(\x1b\[1m)(\[TEMP_HOME\]/[^\s\x1b]+\.toml)(\x1b\[m|\n|$)",
        "$1--- a$2$3",
    );
}

/// Catch temp paths under whichever roots the suite actually creates them in.
///
/// Two roots are live: the fixtures use [`test_temp_root`], and a test that
/// reaches for `tempfile` directly lands in the OS temp dir — which CI may
/// point somewhere non-standard (e.g. D:\tmp for faster I/O on Windows).
/// Deriving both at runtime covers them without another hardcoded platform
/// path; `add_project_id_filters` keeps the hardcoded set for paths that
/// arrive from a subprocess whose temp dir isn't ours.
fn add_os_temp_dir_filter(settings: &mut insta::Settings) {
    for root in [std::env::temp_dir(), test_temp_root().to_path_buf()] {
        let root_str = root.to_string_lossy().replace('\\', "/");
        let root_str = root_str.trim_end_matches('/').to_string();

        let canonical = canonicalize(&root).unwrap_or_else(|_| root.clone());
        let canonical_str = canonical.to_string_lossy().replace('\\', "/");
        let canonical_str = canonical_str.trim_end_matches('/').to_string();

        // Canonical (longer) path first so it matches before the shorter one
        // (e.g., /private/var/folders/... before /var/folders/... on macOS).
        settings.add_filter(
            &format!(
                r"'?{}/\.tmp[^/']+/[^)'\s\x1b]+'?",
                regex::escape(&canonical_str)
            ),
            "[PROJECT_ID]",
        );
        if canonical_str != root_str {
            settings.add_filter(
                &format!(r"'?{}/\.tmp[^/']+/[^)'\s\x1b]+'?", regex::escape(&root_str)),
                "[PROJECT_ID]",
            );
        }
    }
}

fn add_project_id_filters(settings: &mut insta::Settings) {
    settings.add_filter(
        r"/private/var/folders/[^/]+/[^/]+/T/\.[^/]+/[^)'\s\x1b]+",
        "[PROJECT_ID]",
    );
    settings.add_filter(
        r"/var/folders/[^/]+/[^/]+/T/\.[^/]+/[^)'\s\x1b]+",
        "[PROJECT_ID]",
    );
    settings.add_filter(
        r"/private/tmp/(?:[^/]+/)*\.tmp[^/]+/[^)'\s\x1b]+",
        "[PROJECT_ID]",
    );
    settings.add_filter(r"/tmp/(?:[^/]+/)*\.tmp[^/]+/[^)'\s\x1b]+", "[PROJECT_ID]");
    settings.add_filter(
        r"[A-Z]:/Users/[^/]+/AppData/Local/Temp/\.tmp[^/]+/[^)'\s\x1b]+",
        "[PROJECT_ID]",
    );
    settings.add_filter(
        r"'[A-Z]:/Users/[^/]+/AppData/Local/Temp/\.tmp[^/]+/[^']+'",
        "[PROJECT_ID]",
    );
    settings.add_filter(r"~/([a-zA-Z0-9_-]+)", "_PARENT_/$1");
    settings.add_filter(r"'\[PROJECT_ID\]'", "[PROJECT_ID]");
    settings.add_filter(r"HOME: .*/\.tmp[^/\s]+", "HOME: [TEST_HOME]");
}

/// Create configured insta Settings for snapshot tests
///
/// This extracts the common settings configuration while allowing the
/// `assert_cmd_snapshot!` macro to remain in test files for correct module path capture.
pub fn setup_snapshot_settings(repo: &TestRepo) -> insta::Settings {
    setup_snapshot_settings_for_paths_with_home(repo.root_path(), &HashMap::new(), None)
}

/// Full snapshot settings - path filters AND ANSI cleanup.
/// Use this with `settings.bind()` for assert_cmd_snapshot! tests.
/// Clones current settings (which may already have minimal path filters from TestRepo).
pub fn setup_snapshot_settings_for_paths(
    root: &Path,
    worktrees: &HashMap<String, PathBuf>,
) -> insta::Settings {
    setup_snapshot_settings_for_paths_with_home(root, worktrees, None)
}

/// Internal implementation with optional temp_home support.
///
/// When `temp_home` is provided, we create fresh settings rather than cloning current settings.
/// This is critical because TestRepo's snapshot guard may have already added PROJECT_ID filters,
/// and cloning would inherit those filters which would be applied BEFORE our TEMP_HOME filter.
fn setup_snapshot_settings_for_paths_with_home(
    root: &Path,
    worktrees: &HashMap<String, PathBuf>,
    temp_home: Option<&Path>,
) -> insta::Settings {
    // When temp_home is provided, start fresh to ensure TEMP_HOME filter is applied before
    // any inherited PROJECT_ID filters. Otherwise, clone current settings for consistency.
    let mut settings = if temp_home.is_some() {
        insta::Settings::new()
    } else {
        insta::Settings::clone_current()
    };
    settings.set_snapshot_path("../snapshots");
    add_snapshot_path_prelude_filters(&mut settings);
    add_repo_and_worktree_path_filters(&mut settings, root, worktrees);
    add_placeholder_cleanup_filters(&mut settings);
    add_temp_path_placeholder_filters(&mut settings);
    if let Some(temp_home) = temp_home {
        add_temp_home_filters(&mut settings, temp_home);
    }
    add_os_temp_dir_filter(&mut settings);
    add_project_id_filters(&mut settings);

    add_standard_env_redactions(&mut settings);

    add_remove_stats_byte_filter(&mut settings);

    // Normalize the platform shell basename so cross-platform snapshots match.
    // `wt step {commit,squash} --dry-run` renders the LLM shell invocation,
    // which is `sh` on Unix and `bash.exe` on Windows (Git Bash). No `\b`: the
    // syntax-highlighted output puts an ANSI code (`...m`) immediately before
    // `bash`, and `m` is a word char so `\bbash` wouldn't see a word boundary.
    settings.add_filter(r"bash\.exe", "sh");

    // Filter out Git hint messages that vary across Git versions
    // These hints appear during rebase conflicts and can differ between versions
    // Pattern matches lines with gutter formatting + "hint:" + message + newline
    // The gutter is: ESC[107m (bright white bg) ESC[0m followed by spaces
    settings.add_filter(r"(?m)^\x1b\[107m \x1b\[0m {1,2}hint:.*\n", "");

    // Normalize Git error message format differences across versions
    // Older Git (< 2.43): "Could not apply SHA... # commit message"
    // Newer Git (>= 2.43): "Could not apply SHA... commit message"
    // Add the "# " prefix to newer Git output for consistency with snapshots
    // Match if followed by a letter/character (not "#")
    settings.add_filter(
        r"(Could not apply [0-9a-f]{7,40}\.\.\.) ([A-Za-z])",
        "$1 # $2",
    );

    // Git 2.56 names ambiguous remote-tracking branches; older Git reports
    // the same failed worktree-add lookup as an invalid reference.
    settings.add_filter(
        r"fatal: '([^'\r\n]+)' matched multiple \(\d+\) remote tracking branches",
        "fatal: invalid reference: $1",
    );

    // Normalize OS-specific error messages in gutter output
    // Ubuntu may produce "Broken pipe (os error 32)" instead of the expected error
    // when capturing stderr from shell commands due to timing/buffering differences
    settings.add_filter(r"Broken pipe \(os error 32\)", "Error: connection refused");

    // Normalize shell "command not found" errors across platforms
    // - macOS: "sh: nonexistent-command: command not found"
    // - Windows Git Bash: "/usr/bin/bash: line 1: nonexistent-command: command not found"
    // - Linux (dash): "sh: 1: nonexistent-command: not found"
    // Normalize to a consistent format
    settings.add_filter(
        r"(?:/usr/bin/bash: line \d+|sh(?:: line \d+)?|bash)(?:: \d+)?: ([^:]+): (?:command )?not found",
        "sh: $1: command not found",
    );

    // Filter out PowerShell lines that differ between Windows and Unix.
    // On Windows, PowerShell profile paths use Documents\PowerShell\... while Unix uses
    // ~/.config/powershell/..., and PowerShell scanning is auto-enabled on Windows.
    // These targeted patterns strip platform-dependent output without affecting:
    // - "Detected shell: powershell" diagnostics (no colon after powershell)
    // - Clap help/error messages listing available shells
    // ANSI codes can appear between "powershell" and ":" in styled output (e.g.,
    // "\x1b[1mpowershell\x1b[22m:"), so we allow optional escape sequences in the match.
    settings.add_filter(r"(?m)^.*[Pp]owershell(?:\x1b\[[0-9;]*m)*:.*\n", ""); // status: "○ powershell: ..."
    settings.add_filter(r"(?m)^.*No .*powershell.* shell extension.*\n", ""); // uninstall hints
    settings.add_filter(r"(?m)^.*shell init powershell.*\n", ""); // gutter config content
    settings.add_filter(r"(?m)^.*for powershell .*\n", ""); // install success lines

    // Normalize Windows executable extension in help output
    // On Windows, clap shows "wt.exe" instead of "wt"
    settings.add_filter(r"wt\.exe", "wt");

    // Normalize version strings in `wt config show` OTHER section
    // wt version can be: v0.8.5, v0.8.5-2-gabcdef, v0.8.5-dirty, or bare git hash (b9ffe83)
    // Format: "○ wt: <bold>VERSION</>" on its own line
    settings.add_filter(
        r"(wt: \x1b\[1m)(?:v[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9]+-g[0-9a-f]+)?(?:-dirty)?|[0-9a-f]{7,40}(?:-dirty)?)",
        "${1}[VERSION]",
    );
    // git version format: "○ git: <bold>VERSION</>" (e.g., "2.47.1")
    settings.add_filter(
        r"(git: \x1b\[1m)[0-9]+\.[0-9]+\.[0-9]+[^\x1b]*",
        "${1}[VERSION]",
    );
    // Version check: "Up to date (<bold>VERSION</>)" or "current: VERSION)"
    // version_str() can be: v0.8.5, v0.8.5-2-gabcdef, v0.8.5-dirty, 0.8.5, or bare hash (8465a1f)
    settings.add_filter(
        r"(current: |Up to date \(\x1b\[1m)(?:v?[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9]+-g[0-9a-f]+)?(?:-dirty)?|[0-9a-f]{7,40}(?:-dirty)?)",
        "${1}[VERSION]",
    );

    // Collapse build-mode (debug|release) so snapshots survive both cargo's
    // debug builds and crane/release builds (notably the nightly nix-flake
    // sandbox). The pattern is anchored on `/target/.../wt` so it matches
    // the bin path in "Invoked as:" / "Binary invoked as:" / diagnostic
    // hint output without touching unrelated `target/` paths. The optional
    // segment collapses the pinned spawn path (`testing::pin_test_binary`'s
    // `wt-test-bin/<mtime>-<len>/wt`), whose key would otherwise leak a
    // build-specific value into snapshots.
    settings.add_filter(
        r"/target/(?:debug|release)/(?:wt-test-bin/[0-9a-f]+-[0-9a-f]+/)?wt",
        "/target/[BUILD_MODE]/wt",
    );

    // Normalize shell probe binary paths
    // Shell probe reports the actual binary location which varies by system
    // Format: "is binary at <bold>PATH</>, not function"
    settings.add_filter(
        r"(is binary at \x1b\[1m)[^\x1b]+(/wt|/wt\.exe)(\x1b\[22m)",
        "${1}[BINARY_PATH]$2$3",
    );

    // Normalize commit hashes throughout output.
    // Git on Windows produces different tree hashes due to filemode handling, causing
    // commit hashes to differ between platforms. Redact to [HASH] for consistency.
    //
    // Pattern 1: "Squashed @ <hash>" and "Committed @ <hash>" messages
    // Format: "Squashed @ " + optional dim code + 7-char hex hash + optional reset
    settings.add_filter(
        r"(Squashed|Committed) @ (?:\x1b\[2m)?[a-f0-9]{7}(?:\x1b\[22m)?",
        "$1 @ [HASH]",
    );
    // Pattern 2: "Merging/Pushing N commit(s) to branch @ <hash>" messages
    // Format: "@ " + dim code + 7-char hex hash + reset
    settings.add_filter(r"@ \x1b\[2m[a-f0-9]{7}\x1b\[22m", "@ \x1b[2m[HASH]\x1b[22m");
    // Pattern 3: Git log style "* <hash> message" lines
    // Format: "* " + yellow code + 7-char hex hash + reset
    settings.add_filter(r"\* \x1b\[33m[a-f0-9]{7}\x1b\[m", "* \x1b[33m[HASH]\x1b[m");

    // Last so every placeholder established above (e.g. [TEST_CONFIG],
    // [PROJECT_ID], [TEMP_HOME], [HASH]) is in place when we strip styling
    // wrappers around it.
    add_placeholder_ansi_strip_filter(&mut settings);

    settings
}

/// Create configured insta Settings for snapshot tests with a temporary home directory
///
/// This extends `setup_snapshot_settings` by adding a filter for the temporary home directory.
/// Use this for tests that need both a TestRepo and a temporary home (for user config testing).
///
/// IMPORTANT: The temp_home filter is added BEFORE the generic [PROJECT_ID] filters.
/// Otherwise, paths like /tmp/.tmpXXX/.config/worktrunk/config.toml would match [PROJECT_ID] first.
pub fn setup_snapshot_settings_with_home(repo: &TestRepo, temp_home: &TempDir) -> insta::Settings {
    setup_snapshot_settings_for_paths_with_home(
        repo.root_path(),
        &HashMap::new(),
        Some(temp_home.path()),
    )
}

/// Create configured insta Settings for snapshot tests with only a temporary home directory
///
/// Use this for tests that don't need a TestRepo but do need a temporary home directory
/// (e.g., shell configuration tests, config init tests).
pub fn setup_home_snapshot_settings(temp_home: &TempDir) -> insta::Settings {
    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path("../snapshots");
    // Canonicalize to match paths in output (macOS /var -> /private/var)
    let canonical_home =
        canonicalize(temp_home.path()).unwrap_or_else(|_| temp_home.path().to_path_buf());
    settings.add_filter(
        &regex::escape(&canonical_home.to_string_lossy()),
        "[TEMP_HOME]",
    );
    settings.add_filter(r"\\", "/");
    // Filter out PowerShell lines (see main filter in setup_snapshot_settings_for_paths_with_home for details)
    settings.add_filter(r"(?m)^.*[Pp]owershell(?:\x1b\[[0-9;]*m)*:.*\n", "");
    settings.add_filter(r"(?m)^.*No .*powershell.* shell extension.*\n", "");
    settings.add_filter(r"(?m)^.*shell init powershell.*\n", "");
    settings.add_filter(r"(?m)^.*for powershell .*\n", "");
    // Normalize Windows executable extension in help output
    settings.add_filter(r"wt\.exe", "wt");
    // Normalize git "not a git repository" messages across environments.
    // Local:     "fatal: not a git repository (or any parent up to mount point /)\n
    //             Stopping at filesystem boundary (GIT_DISCOVERY_ACROSS_FILESYSTEM not set)."
    // CI/Docker: "fatal: not a git repository (or any of the parent directories): .git"
    settings.add_filter(
        r"fatal: not a git repository \(or any[^\n]*(?:\n[^\n]*filesystem boundary[^\n]*)?",
        "fatal: not a git repository [GIT_DISCOVERY_MSG]",
    );
    // Normalize thread IDs in panic messages (vary across runs)
    settings.add_filter(r"thread '([^']+)' \(\d+\)", "thread '$1'");
    add_standard_env_redactions(&mut settings);
    add_placeholder_ansi_strip_filter(&mut settings);

    settings
}

/// Create configured insta Settings for snapshot tests with a temp directory
///
/// Use this for tests that don't use TestRepo but need temp path redaction and
/// standard env var redactions (e.g., bare repository tests).
pub fn setup_temp_snapshot_settings(temp_path: &std::path::Path) -> insta::Settings {
    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path("../snapshots");

    // Filter temp paths in output — multiple forms needed for cross-platform:
    // 1. Canonical path (macOS: /private/tmp needs the canonical /private form)
    // 2. Raw path as provided
    // 3. Regex matching the unique temp dir name with any prefix (Windows:
    //    format_path_for_display replaces $HOME with ~, producing ~/AppData/...
    //    which doesn't match the raw path. Match by unique dir name instead.)
    if let Ok(canonical) = dunce::canonicalize(temp_path) {
        let canonical_str = canonical.to_str().unwrap();
        let temp_str = temp_path.to_str().unwrap();
        if canonical_str != temp_str {
            settings.add_filter(&regex::escape(canonical_str), "[TEMP]");
        }
    }
    settings.add_filter(&regex::escape(temp_path.to_str().unwrap()), "[TEMP]");
    // Match the unique temp dir name with any path prefix (handles ~/AppData/... on Windows)
    if let Some(dir_name) = temp_path.file_name().and_then(|n| n.to_str()) {
        // Consume optional leading quote from shell_escape (format_path_for_display
        // wraps non-home paths in single quotes on Windows).
        let pattern = format!(r"'?[^\s]*{}", regex::escape(dir_name));
        settings.add_filter(&pattern, "[TEMP]");
    }
    settings.add_filter(r"\\", "/");
    // Clean up trailing shell-escape quote after [TEMP] replacement — the leading
    // quote is consumed by the dir-name regex, but the trailing one remains after
    // the file name (e.g., [TEMP]/test-config.toml' → [TEMP]/test-config.toml).
    settings.add_filter(r"(\[TEMP\]/[^\s]*)'", "$1");
    // Normalize Windows executable extension in help output
    settings.add_filter(r"wt\.exe", "wt");

    add_standard_env_redactions(&mut settings);
    add_remove_stats_byte_filter(&mut settings);
    add_placeholder_ansi_strip_filter(&mut settings);

    settings
}

/// Normalize byte counts inside the `(N files · X UNIT)` stats parenthetical
/// emitted by `wt remove --foreground`.
///
/// The walk in `remove_dir_with_progress` hits the renamed worktree's `.git`
/// pointer file, whose content is the gitdir's absolute path — so the byte
/// total is sensitive to the temp-dir prefix (macOS `/var/folders/...` vs
/// Linux `/tmp/...` vs Windows). The literal `(...files · X UNIT)` shape is
/// unique enough to leave the deterministic copy-ignored summary
/// (`Copied N files · X B`, whose own parenthetical carries the reflink split
/// rather than a byte count) untouched, so the regex doesn't depend on ANSI
/// styling and works in both colored and `NO_COLOR` test environments.
fn add_remove_stats_byte_filter(settings: &mut insta::Settings) {
    settings.add_filter(
        r"(\(\d+ files? · )\d+(?:\.\d+)? (B|KiB|MiB|GiB|TiB)",
        "${1}[BYTES] $2",
    );
}

// =============================================================================
// PTY Test Filters
// =============================================================================
//
// PTY-based tests (shell wrappers, approval prompts, TUI picker) capture output
// from pseudo-terminals. This output has platform-specific artifacts that need
// normalization for stable snapshots.
//
// These filters consolidate patterns that were previously scattered across
// individual `normalize_*` functions in each test file. Using insta filters
// instead of custom normalization functions:
// - Reduces code duplication
// - Ensures consistent normalization across all PTY tests
// - Makes it easier to add new normalizations in one place
//
// Usage:
//   let mut settings = insta::Settings::clone_current();
//   add_pty_filters(&mut settings);
//   settings.bind(|| {
//       assert_snapshot!(output);
//   });

/// Add filters for PTY-specific artifacts that vary between platforms.
///
/// Note: CRLF normalization is done eagerly in PTY exec functions, not here.
pub fn add_pty_filters(settings: &mut insta::Settings) {
    // macOS PTYs emit ^D (literal caret-D) followed by backspaces (0x08)
    // when EOF is signaled. Linux PTYs don't. Strip these for consistency.
    settings.add_filter(r"\^D\x08+", "");

    // An interactive shell puts each child it forks into its own process
    // group, and reports a failed `setpgid` on its own stderr:
    //
    //     bash: child setpgid (42242 to 42242): Operation not permitted
    //
    // Whether that call loses its race with the child's own `setpgid`/exec is
    // up to host scheduling, so the line appears in a handful of runs and in
    // none of the others (observed once on macOS CI, actions/runs/35065804093).
    // It is the shell describing its own job-control bookkeeping, not anything
    // `wt` wrote, and the bash arm of the wrapper harness folds stderr into
    // stdout (`exec 2>&1`) so that leaked job-control *notifications* are
    // visible to tests — those stay visible, since `assert_no_job_control_messages`
    // matches the `[1] 12345` / `[1]+ Done` shape this filter does not touch.
    //
    // The shell writes the line whenever the race resolves, so it need not
    // start a line: it has also landed straight after the capture's trailing
    // `\x1b[0m`, with no newline between (macOS CI, actions/runs/35132033122).
    // The pattern therefore starts at a line start or right after an SGR
    // escape, and keeps the escape. A bare unanchored `\w+` would instead eat
    // the tail of whatever word preceded the shell's name.
    settings.add_filter(
        r"(?m)(^|\x1b\[[0-9;]*m)\w+: child setpgid \(\d+ to \d+\): [^\n]*\n?",
        "$1",
    );
}

/// Add filters for binary paths (target/debug/wt) in PTY output.
///
/// Test binaries are run from the cargo target directory, which varies.
pub fn add_pty_binary_path_filters(settings: &mut insta::Settings) {
    // Match paths ending in target/.../{debug,release}/wt — covers the
    // default layout (`target/debug/wt`), cargo-llvm-cov (`llvm-cov-target/`),
    // cargo-affected (`affected/build/`, max-sixty/cargo-affected#12), and
    // cross-target builds (e.g. `target/x86_64-unknown-linux-musl/debug/wt`
    // from the nightly `release-target` matrix).
    //
    // Include the literal `[BUILD_MODE]` placeholder so this filter still
    // collapses to `[BIN]` when the prelude's `target/(debug|release)/wt`
    // → `target/[BUILD_MODE]/wt` rewrite has already run. The optional
    // segment covers the pinned spawn path (`testing::pin_test_binary`'s
    // `wt-test-bin/<mtime>-<len>/wt`).
    settings.add_filter(
        r"[^\s]+/target/(?:[^/\s]+/)*(?:debug|release|\[BUILD_MODE\])/(?:wt-test-bin/[0-9a-f]+-[0-9a-f]+/)?wt",
        "[BIN]",
    );
}

/// Shell-visible exit status, including a CLI terminated by its native signal.
pub fn shell_exit_code(status: &std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
    }
    #[cfg(not(unix))]
    status.code()
}

/// Runs `cmd` with `stdin` while `repo`'s `config.lock` is held, releasing the
/// lock only after `wt` has failed a `git config` write against it.
///
/// A lock released on a timer lets a `wt` that reaches its write late never
/// meet it; holding it until the failed write shows up on stderr
/// (`RUST_LOG=debug` logs each git command) means the write succeeds only if
/// `wt` waits and retries. Git's own lock wait (Git 2.56+) is turned off so the
/// retry exercised is `wt`'s, which older Gits rely on.
pub fn output_with_config_lock_held(
    repo: &TestRepo,
    mut cmd: std::process::Command,
    stdin: &[u8],
) -> std::process::Output {
    use ansi_str::AnsiStr;
    use std::io::{BufRead, Read, Write};
    use std::process::Stdio;

    repo.run_git(&["config", "core.configLockTimeout", "0"]);
    let lock = repo.root_path().join(".git/config.lock");
    std::fs::write(&lock, "").unwrap();

    let mut child = cmd
        .env("RUST_LOG", "debug")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let mut stdout_pipe = child.stdout.take().unwrap();
    let stdout = std::thread::spawn(move || {
        let mut stdout = Vec::new();
        stdout_pipe.read_to_end(&mut stdout).unwrap();
        stdout
    });

    let mut stderr = Vec::new();
    let mut released = false;
    for line in std::io::BufReader::new(child.stderr.take().unwrap()).split(b'\n') {
        let line = line.unwrap();
        let text = String::from_utf8_lossy(&line).ansi_strip().into_owned();
        if !released && text.contains("✗ git config ") && !text.contains(" --get") {
            std::fs::remove_file(&lock).unwrap();
            released = true;
        }
        stderr.extend_from_slice(&line);
        stderr.push(b'\n');
    }
    let status = child.wait().unwrap();
    let output = std::process::Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr,
    };
    if !released {
        std::fs::remove_file(&lock).unwrap();
    }
    assert!(released, "wt never met the held config.lock: {output:?}");
    output
}

// =============================================================================
// Tests
// =============================================================================

/// PTY capture carrying a shell's failed-`setpgid` diagnostic alongside the
/// job-control notifications the wrapper tests assert on — once at a line
/// start, and once appended to the capture's trailing SGR reset.
#[cfg(test)]
const SETPGID_NOISE_SAMPLE: &str = "bash: child setpgid (42242 to 42242): Operation not permitted
[1] 42243
Switched to worktree for feature-api
[1]+ Done                    wt hook post-start
\x1b[0mbash: child setpgid (64019 to 64019): Operation not permitted
";

#[cfg(test)]
mod tests {
    use super::*;
    use insta::assert_snapshot;
    use rstest::rstest;

    /// A shell's own failed-`setpgid` diagnostic is host scheduling noise that
    /// lands in the middle of a PTY snapshot, while the job-control
    /// *notifications* the wrapper tests watch for must survive the filters.
    #[test]
    fn pty_filters_drop_the_setpgid_diagnostic_but_keep_job_control_notices() {
        let mut settings = insta::Settings::clone_current();
        add_pty_filters(&mut settings);
        // Runs after the PTY filters, so it shows the reset they must keep.
        settings.add_filter(r"\x1b\[0m", "[RESET]");
        settings.bind(|| {
            assert_snapshot!(SETPGID_NOISE_SAMPLE, @r"
            [1] 42243
            Switched to worktree for feature-api
            [1]+ Done                    wt hook post-start
            [RESET]
            ");
        });
    }

    /// The uplifted `target/debug/wt` is removed and recreated by any
    /// concurrent `cargo build`, so the suite spawns a pinned hardlink
    /// instead (`testing::pin_test_binary`). The pin must keep serving the
    /// observed binary through that unlink, converge across processes
    /// observing the same binary, and track a rebuild as a new entry.
    #[test]
    fn pin_test_binary_tracks_generations_and_survives_unlink() {
        let dir = worktrunk::testing::test_tempdir();
        let src = dir.path().join("wt");
        std::fs::write(&src, "generation A").unwrap();

        let pinned_a = worktrunk::testing::pin_test_binary(&src);
        assert_ne!(pinned_a, src);
        assert_eq!(worktrunk::testing::pin_test_binary(&src), pinned_a);

        // The uplift: the observed path vanishes; the pin doesn't.
        std::fs::remove_file(&src).unwrap();
        assert_eq!(std::fs::read(&pinned_a).unwrap(), b"generation A");

        // A rebuilt binary (the lengths differ, so the key differs whatever
        // the filesystem's mtime granularity) pins beside the old entry,
        // which keeps serving processes that observed the old binary.
        std::fs::write(&src, "generation B, rebuilt").unwrap();
        let pinned_b = worktrunk::testing::pin_test_binary(&src);
        assert_ne!(pinned_b, pinned_a);
        assert_eq!(std::fs::read(&pinned_b).unwrap(), b"generation B, rebuilt");
        assert_eq!(std::fs::read(&pinned_a).unwrap(), b"generation A");
    }

    /// The uplift window itself: a pin attempt landing while the binary is
    /// momentarily absent polls until it reappears rather than failing the
    /// spawn — the exact `NotFound` gap a concurrent cargo opens.
    #[test]
    fn pin_test_binary_rides_out_the_uplift_window() {
        let dir = worktrunk::testing::test_tempdir();
        let src = dir.path().join("wt");
        let writer = {
            let src = src.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(100));
                std::fs::write(&src, "late binary").unwrap();
            })
        };
        let pinned = worktrunk::testing::pin_test_binary(&src);
        writer.join().unwrap();
        assert_eq!(std::fs::read(&pinned).unwrap(), b"late binary");
    }

    /// A non-transient error (here `ENOTDIR`: a path component is a file)
    /// surfaces immediately rather than being retried as an uplift window.
    /// Unix-only: Windows reports this shape as `NotFound`, which correctly
    /// takes the retry path there.
    #[cfg(unix)]
    #[test]
    #[should_panic(expected = "failed to pin test binary")]
    fn pin_test_binary_surfaces_non_transient_errors() {
        let dir = worktrunk::testing::test_tempdir();
        let file = dir.path().join("wt");
        std::fs::write(&file, "not a directory").unwrap();
        let _ = worktrunk::testing::pin_test_binary(&file.join("child"));
    }

    /// `wt_bin()` pins the binary against concurrent-build uplifts. A spawn
    /// naming the `CARGO_BIN_EXE_wt` path directly bypasses the pin and can
    /// hit the uplift's `NotFound` window, so the variable has exactly one
    /// reader: `wt_bin()` itself.
    #[test]
    fn test_wt_spawns_are_pinned() {
        // Built from parts so this file doesn't match its own needle.
        let needle = ["CARGO_BIN_EXE_", "wt\""].concat();
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut offenders = Vec::new();
        // Counted per root rather than in aggregate: the sole offender lives
        // under `src`, so the equality below is satisfied by that root alone
        // and would pass unchanged if `tests` or `benches` stopped yielding
        // `.rs` files — the absence claim silently narrowing to one third of
        // what it names. See "Guards that scan source text" in
        // `tests/AGENTS.md`.
        for dir in ["src", "tests", "benches"] {
            let seen = scan_for_needle(&root.join(dir), &needle, root, &mut offenders);
            assert!(
                seen > 0,
                "{dir}/ holds no .rs files — this guard asserts absence, so it \
                 would now be passing over nothing there"
            );
        }
        assert_eq!(
            offenders,
            vec![PathBuf::from("src/testing/mod.rs")],
            "spawn wt via wt_bin() (or a helper that does), never via \
             CARGO_BIN_EXE_wt directly — the uplifted path can vanish under \
             a concurrent cargo build"
        );
    }

    /// Collect files under `dir` containing `needle`, returning how many `.rs`
    /// files were read. `#[must_use]` for the same reason `visit_files` is:
    /// the caller asserts absence, so it has to answer for coverage.
    #[must_use]
    fn scan_for_needle(
        dir: &Path,
        needle: &str,
        root: &Path,
        offenders: &mut Vec<PathBuf>,
    ) -> usize {
        super::source_scan::visit_files(dir, "rs", "spawn-pin scan", &mut |path, contents| {
            if contents.contains(needle) {
                offenders.push(path.strip_prefix(root).unwrap().to_path_buf());
            }
        })
    }

    /// Every PTY spawn routes through [`configure_pty_command`] (directly or
    /// via `shell_command` / `build_pty_command`), and it is the only floor
    /// the shell-wrapper suite gets: those call sites layer fixture paths and
    /// an identity on top, never `pty_env_vars`. `useConfigOnly` fires only
    /// where an identity is missing, so no wrapper assertion would notice the
    /// floor going missing — this pins it instead.
    #[test]
    fn configure_pty_command_carries_the_git_config_floor() {
        let mut cmd = portable_pty::CommandBuilder::new("true");
        configure_pty_command(&mut cmd);
        for (key, value) in worktrunk::shell_exec::HERMETIC_TEST_GIT_ENV {
            assert_eq!(
                cmd.get_env(key),
                Some(std::ffi::OsStr::new(value)),
                "{key} missing from configure_pty_command"
            );
        }
    }

    #[rstest]
    fn test_commit_with_age(repo: TestRepo) {
        // TestRepo::standard() already includes one initial commit from fixture

        // Create commits with specific ages
        repo.commit_with_age("One hour ago", HOUR);
        repo.commit_with_age("One day ago", DAY);
        repo.commit_with_age("One week ago", WEEK);
        repo.commit_with_age("Ten minutes ago", 10 * MINUTE);

        // Verify commits were created (1 from fixture + 4 = 5 commits)
        let output = repo.git_command().args(["log", "--oneline"]).run().unwrap();
        let log = String::from_utf8_lossy(&output.stdout);
        assert_eq!(log.lines().count(), 5);
    }

    /// Regression: a `<bold>{path}</>` warning has to land on the same snapshot
    /// regardless of whether `format_path_for_display` returned the absolute
    /// (macOS) or tilde (Linux) form. The path-substitution filter has to
    /// catch both alternatives, and the late ANSI-strip pass has to remove the
    /// styling wrappers around the resulting placeholder.
    #[test]
    fn placeholder_strip_collapses_styled_paths_cross_platform() {
        let mut settings = insta::Settings::new();
        add_temp_path_placeholder_filters(&mut settings);
        add_placeholder_ansi_strip_filter(&mut settings);

        // macOS: format_path_for_display falls through to the absolute form
        // because HOME is canonicalized (/private/var) but the path isn't.
        let macos = "▲ \x1b[1m/var/folders/abc/T/.tmpXYZ/test-config.toml\x1b[22m failed";
        // Linux CI: HOME == tempdir, so the prefix strips to a clean tilde
        // form with no `.tmp...` segment between `~` and the filename.
        let linux_home_eq_tempdir = "▲ \x1b[1m~/test-config.toml\x1b[22m failed";
        // Linux dev box: HOME != tempdir but tempdir lives under HOME, so the
        // tilde form keeps the `.tmpXYZ/` segment.
        let linux_home_above_tempdir = "▲ \x1b[1m~/.tmpXYZ/test-config.toml\x1b[22m failed";

        settings.bind(|| {
            assert_snapshot!(macos, @"▲ [TEST_CONFIG] failed");
            assert_snapshot!(linux_home_eq_tempdir, @"▲ [TEST_CONFIG] failed");
            assert_snapshot!(linux_home_above_tempdir, @"▲ [TEST_CONFIG] failed");
        });
    }
}
