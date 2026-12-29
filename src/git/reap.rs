//! Discover and terminate processes whose working directory is under a
//! worktree, for `wt remove --reap` (experimental).
//!
//! # Purpose
//!
//! Removing a worktree leaves behind any long-running process started inside
//! it — a `post-start` dev server, a watcher, a language server — still
//! holding ports and file handles. `--reap` opts into terminating those
//! processes as part of removal.
//!
//! # Discovery
//!
//! Processes are discovered by working directory: any process whose `cwd` is
//! at or under the worktree path. Linux reads `/proc/<pid>/cwd` directly so a
//! system-wide `lsof` scan cannot time out and hide all candidates. Other Unix
//! systems use `lsof -d cwd`; [`parse_lsof_cwd`] parses its output. Both paths
//! skip processes whose cwd cannot be read and filter by the worktree prefix.
//!
//! # Data-safety contract
//!
//! Killing a process the user did not mean to kill — an editor with unsaved
//! buffers, an interactive shell — is exactly the silent loss-of-work the
//! project refuses without explicit consent. So `--reap` keeps every process
//! that someone is using, and every ancestor of one, since killing the parent
//! ends the child too (`detached_pids`):
//!
//! - **A process holding a controlling terminal**: an interactive shell or a
//!   terminal editor (`vim`, `nvim`, `emacs -nw`). Its ancestors include the
//!   tmux or Zellij server it runs in, which holds no terminal itself and keeps
//!   the directory it was started in as its cwd, though its panes may belong to
//!   other projects.
//! - **The current `wt` process**: its ancestors include an agent or editor
//!   that ran `wt` without a terminal.
//!
//! What remains is detached: dev servers, watchers, daemons.
//!
//! cwd-based discovery is also **under-inclusive by design**: a daemon that
//! forked and `chdir`'d away, or reparented to pid 1, no longer reports a cwd
//! under the path and is not found. Those are what [`wt step tether`] is built
//! to reap (it kills the whole process group). `--reap` and `tether` cover
//! different gaps and are not substitutes.
//!
//! # Platform
//!
//! Unix only. Windows has no cheap per-process cwd, so the whole module is
//! `#[cfg(unix)]` and the `wt remove` command rejects `--reap` there.
//!
//! [`wt step tether`]: https://worktrunk.dev/step/#wt-step-tether

#![cfg(unix)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use crate::shell_exec::Cmd;

/// How long [`reap_pids`] waits for processes to exit on `SIGTERM` before
/// `SIGKILL`. Bounded so a process that ignores `SIGTERM` can't stall `wt`.
const REAP_KILL_DEADLINE: Duration = Duration::from_millis(1500);

/// One process discovered under a worktree: its PID, short command name, and
/// the working directory reported by the platform's process probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CwdProcess {
    pub pid: u32,
    /// Short command name from `/proc` or `lsof`.
    pub command: String,
    pub cwd: PathBuf,
}

/// Timeout for the `lsof` / `ps` probes. Discovery is opt-in and off the hot
/// path, but a hung probe should still not stall removal indefinitely. The
/// PowerShell profile query (`shell::paths`) shares this bound.
///
/// Tests override via `WORKTRUNK_TEST_PROBE_TIMEOUT_MS` (set generously in
/// `STATIC_TEST_ENV_VARS`): under suite load a probe's spawn alone can stall
/// past the production bound, and the timeout's fail-safe empty result then
/// reads as "no processes to reap" — a load-dependent test outcome.
pub(crate) fn probe_timeout() -> Duration {
    let ms = std::env::var("WORKTRUNK_TEST_PROBE_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5_000);
    Duration::from_millis(ms)
}

/// Parse `lsof -d cwd -F pcn` field output into one [`CwdProcess`] per process.
///
/// `lsof` field output emits one record per line, prefixed by a field id:
/// `p<pid>` opens a new process, `c<command>` names it, and `n<path>` gives the
/// cwd (there is exactly one cwd file per process, selected by `-d cwd`). A
/// process contributes a [`CwdProcess`] only once its `n` (cwd path) line is
/// seen; records missing a path are skipped.
pub fn parse_lsof_cwd(stdout: &str) -> Vec<CwdProcess> {
    let mut out = Vec::new();
    let mut pid: Option<u32> = None;
    let mut command = String::new();

    for line in stdout.lines() {
        let Some((tag, rest)) = line.split_at_checked(1) else {
            continue;
        };
        match tag {
            "p" => {
                pid = rest.trim().parse::<u32>().ok();
                command = String::new();
            }
            "c" => command = rest.to_string(),
            "n" => {
                if let Some(pid) = pid {
                    out.push(CwdProcess {
                        pid,
                        command: command.clone(),
                        cwd: PathBuf::from(rest),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// The processes `--reap` may kill, from `ps -A -o pid=,ppid=,tty=` output:
/// all but those holding a controlling terminal, `self_pid`, and the ancestors
/// of either.
///
/// `ps` prints one line per process: its PID, its parent's, then the
/// controlling terminal or a "none" marker (`?` / `??` on Linux/macOS, `-` on
/// some platforms). A line missing the tty column counts as **having** a
/// terminal, so an unparsable reading never turns into a reap. Real
/// `ps -o tty=` always fills the column, so this only guards the anomaly.
fn detached_pids(ps_stdout: &str, self_pid: u32) -> HashSet<u32> {
    let mut parents: HashMap<u32, Option<u32>> = HashMap::new();
    let mut kept = vec![self_pid];
    for line in ps_stdout.lines() {
        let mut fields = line.split_whitespace();
        let Some(pid) = fields.next().and_then(|pid| pid.parse().ok()) else {
            continue;
        };
        parents.insert(pid, fields.next().and_then(|ppid| ppid.parse().ok()));
        if !matches!(fields.next(), Some(tty) if tty.starts_with('?') || tty == "-") {
            kept.push(pid);
        }
    }
    for pid in kept {
        let mut next = Some(pid);
        // A PID already removed had its ancestors removed with it.
        while let Some(parent) = next.and_then(|pid| parents.remove(&pid)) {
            next = parent;
        }
    }
    parents.into_keys().collect()
}

/// Discover processes whose cwd is at or under `worktree_path`, excluding the
/// current `wt` process. This is the raw discovery step; [`collect_reapable`]
/// then drops the processes `--reap` must keep.
///
/// Best-effort: unreadable or disappeared processes are skipped. On non-Linux
/// Unix, an `lsof` spawn failure yields an empty list. Results are sorted by
/// PID for stable output.
pub fn processes_under(worktree_path: &Path) -> Vec<CwdProcess> {
    let canonical =
        dunce::canonicalize(worktree_path).unwrap_or_else(|_| worktree_path.to_path_buf());
    let self_pid = std::process::id();

    #[cfg(target_os = "linux")]
    let processes = processes_from_proc(Path::new("/proc"));
    #[cfg(not(target_os = "linux"))]
    let processes = processes_from_lsof();

    let mut candidates: Vec<CwdProcess> = processes
        .into_iter()
        .filter(|p| p.pid != self_pid)
        .filter(|p| p.cwd.starts_with(&canonical))
        .collect();
    candidates.sort_by_key(|p| p.pid);
    candidates
}

#[cfg(target_os = "linux")]
fn processes_from_proc(proc_root: &Path) -> Vec<CwdProcess> {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
            let cwd = std::fs::read_link(entry.path().join("cwd")).ok()?;
            let command = std::fs::read_to_string(entry.path().join("comm"))
                .unwrap_or_default()
                .trim_end_matches('\n')
                .to_owned();
            Some(CwdProcess { pid, command, cwd })
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn processes_from_lsof() -> Vec<CwdProcess> {
    // `lsof -d cwd` lists every visible process's cwd. It exits non-zero when
    // some processes are inaccessible (other users), but still prints the
    // accessible ones — so parse whatever stdout we got rather than gating on
    // exit status. Only a spawn failure (lsof missing) means "no data".
    let Ok(output) = Cmd::new("lsof")
        .args(["-d", "cwd", "-F", "pcn"])
        .timeout(probe_timeout())
        .run()
    else {
        return Vec::new();
    };

    parse_lsof_cwd(&String::from_utf8_lossy(&output.stdout))
}

/// Discover the processes eligible for reaping under `worktree_path`.
///
/// Applies the full data-safety contract: [`processes_under`] (cwd prefix),
/// narrowed to the `detached_pids`. A candidate the process table doesn't list
/// is dropped, and a `ps` failure drops them all. Returns candidates sorted by
/// PID for stable output.
pub fn collect_reapable(worktree_path: &Path) -> Vec<CwdProcess> {
    let mut candidates = processes_under(worktree_path);
    if candidates.is_empty() {
        return candidates;
    }

    let detached = Cmd::new("ps")
        .args(["-A", "-o", "pid=,ppid=,tty="])
        .timeout(probe_timeout())
        .run()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| {
            let stdout = String::from_utf8_lossy(&output.stdout);
            detached_pids(&stdout, std::process::id())
        })
        .unwrap_or_default();
    candidates.retain(|p| detached.contains(&p.pid));
    candidates
}

/// `SIGTERM` every PID, wait up to `REAP_KILL_DEADLINE` for them to exit, then
/// `SIGKILL` any survivor. Returns the count confirmed gone.
///
/// Serves `--reap` and [`stop_fsmonitor_daemon`](super::remove::stop_fsmonitor_daemon).
pub fn reap_pids(pids: &[u32]) -> usize {
    // Reject 0 (signals the current process group), our own PID, and values
    // above i32::MAX (wrap to negative PIDs, including -1 which signals every
    // user process).
    let self_pid = std::process::id();
    let valid: Vec<i32> = pids
        .iter()
        .copied()
        .filter(|&pid| pid != self_pid)
        .filter_map(|pid| i32::try_from(pid).ok().filter(|&p| p > 0))
        .collect();
    let send = |pid: i32, signal| kill(Pid::from_raw(pid), signal);
    // Signal `None` only checks existence; `EPERM` means the process exists.
    let is_alive = |pid: i32| matches!(send(pid, None), Ok(()) | Err(Errno::EPERM));

    for &pid in &valid {
        let _ = send(pid, Some(Signal::SIGTERM));
    }
    let start = Instant::now();
    while valid.iter().any(|&pid| is_alive(pid)) && start.elapsed() < REAP_KILL_DEADLINE {
        std::thread::sleep(Duration::from_millis(50));
    }
    for &pid in &valid {
        if is_alive(pid) {
            let _ = send(pid, Some(Signal::SIGKILL));
        }
    }
    valid.iter().filter(|&&pid| !is_alive(pid)).count()
}

/// Pluralized noun for a process count (`"process"` / `"processes"`).
pub fn process_noun(count: usize) -> &'static str {
    if count == 1 { "process" } else { "processes" }
}

/// Human summary of a reap outcome. `Ok` when every process was terminated (the
/// caller renders it as success); `Err` when some survived both `SIGTERM` and
/// `SIGKILL` (rendered as a warning).
pub fn reap_summary(count: usize, gone: usize) -> Result<String, String> {
    let noun = process_noun(count);
    if gone >= count {
        Ok(format!("Reaped {count} {noun}"))
    } else {
        let survived = count - gone;
        Err(format!(
            "Reaped {gone} of {count} {noun}; {survived} ignored SIGTERM & SIGKILL"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn missing_procfs_yields_no_processes() {
        let root = crate::testing::tempdir().unwrap();
        assert!(processes_from_proc(&root.path().join("absent")).is_empty());
    }

    #[test]
    fn parse_lsof_cwd_extracts_pid_command_and_path() {
        let stdout = "\
p101
cnode
fcwd
n/home/user/repo.feature
p202
cesbuild
fcwd
n/home/user/repo.feature/node_modules/.bin
";
        let procs = parse_lsof_cwd(stdout);
        assert_eq!(
            procs,
            vec![
                CwdProcess {
                    pid: 101,
                    command: "node".into(),
                    cwd: PathBuf::from("/home/user/repo.feature"),
                },
                CwdProcess {
                    pid: 202,
                    command: "esbuild".into(),
                    cwd: PathBuf::from("/home/user/repo.feature/node_modules/.bin"),
                },
            ]
        );
    }

    #[test]
    fn parse_lsof_cwd_skips_process_without_cwd_line() {
        // A process whose cwd lsof could not read (no `n` line) is dropped; a
        // blank line and unknown field tags (`f`) are ignored.
        let stdout = "\
p101
cbash

p202
czsh
fcwd
n/home/user/repo.feature
";
        let procs = parse_lsof_cwd(stdout);
        assert_eq!(procs.len(), 1);
        assert_eq!(procs[0].pid, 202);
    }

    #[test]
    fn detached_pids_classifies_terminal_presence() {
        // Linux `?`, macOS `??`, and `-` all mean "no controlling terminal";
        // `pts/2` / `s001` are real terminals. A line without a tty column
        // fails safe as "has terminal", and a line without a pid is dropped.
        let stdout = "\
header junk
  101     1 ?
  202     1 pts/2
  303     1 ??
  404     1 s001
  505     1 -
  606     1
  707
";
        let mut detached: Vec<_> = detached_pids(stdout, 1).into_iter().collect();
        detached.sort();
        assert_eq!(detached, vec![101, 303, 505]);
    }

    #[test]
    fn detached_pids_leaves_out_ancestors_of_terminals_and_self() {
        // 100 is a tmux server: no terminal of its own, a shell in a pane. 300
        // is an agent running `wt` (310) without a terminal. 200 is a dev
        // server with a worker.
        let stdout = "\
    1     0 ?
  100     1 ?
  110   100 pts/1
  120   110 pts/1
  200     1 ?
  210   200 ?
  300     1 ?
  310   300 ?
";
        let mut detached: Vec<_> = detached_pids(stdout, 310).into_iter().collect();
        detached.sort();
        assert_eq!(detached, vec![200, 210]);
    }

    #[test]
    fn discovery_on_nonexistent_path_is_empty() {
        // A path that can't be canonicalized falls back to itself; no live
        // process has a cwd under it, so both discovery layers return empty.
        let missing = Path::new("/nonexistent/worktrunk-reap-xyz");
        assert!(processes_under(missing).is_empty());
        assert!(collect_reapable(missing).is_empty());
    }

    #[test]
    fn reap_summary_reports_success_and_survivors() {
        assert_eq!(process_noun(1), "process");
        assert_eq!(process_noun(2), "processes");
        assert_eq!(reap_summary(1, 1), Ok("Reaped 1 process".into()));
        assert_eq!(reap_summary(3, 3), Ok("Reaped 3 processes".into()));
        assert_eq!(
            reap_summary(3, 1),
            Err("Reaped 1 of 3 processes; 2 ignored SIGTERM & SIGKILL".into())
        );
    }

    /// `reap_pids` against a real process: `SIGTERM` terminates it and the
    /// count comes back confirmed. Discovery is covered in-process by the
    /// `test_remove_reap_kills_process` integration test (which polls
    /// `processes_under` directly); what `--reap` keeps has the `detached_pids`
    /// unit tests, and the spawned `wt` exercises the assembled gate — so this
    /// focuses on the signalling half.
    #[test]
    fn reap_pids_terminates_a_process() {
        use std::process::Command;

        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();

        // Reap the zombie concurrently: `sleep` is a direct child here, so
        // after SIGTERM it lingers as a zombie (still "alive" to `kill(pid,0)`)
        // until `wait()`. Real reap targets are detached, not `wt`'s children,
        // so `reap_pids` sees them vanish. A thread already blocked in
        // `wait()` reaps the zombie the instant it exits, letting the alive
        // check flip within a poll cycle.
        let reaper = std::thread::spawn(move || child.wait().unwrap());
        let gone = reap_pids(&[pid]);
        let status = reaper.join().unwrap();

        assert_eq!(gone, 1, "child {pid} was not confirmed terminated");
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(nix::sys::signal::Signal::SIGTERM as i32)
        );
    }

    /// A process that ignores `SIGTERM` is killed once the wait runs out.
    #[test]
    fn reap_pids_kills_a_process_that_ignores_sigterm() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::Command;

        // The shell creates `ready` once its trap is installed, so `SIGTERM`
        // can't arrive first. `sleep` replaces the shell and still ignores
        // `SIGTERM`.
        let tmp = crate::testing::tempdir().unwrap();
        let ready = tmp.path().join("ready");
        let mut child = Command::new("sh")
            .args(["-c", "trap '' TERM; : > ready; exec sleep 30"])
            .current_dir(tmp.path())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "the trap was never installed");
            std::thread::sleep(Duration::from_millis(10));
        }

        reap_pids(&[child.id()]);
        let status = child.wait().unwrap();

        assert_eq!(status.signal(), Some(Signal::SIGKILL as i32));
    }

    #[test]
    fn reap_pids_ignores_unsafe_pids() {
        // 0 would signal the current process group, self would kill the caller,
        // and values > i32::MAX would wrap to negative PIDs (u32::MAX -> -1
        // signals every user process).
        assert_eq!(
            reap_pids(&[0, std::process::id(), u32::MAX, (i32::MAX as u32) + 1]),
            0
        );
    }
}
