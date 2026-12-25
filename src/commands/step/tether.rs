//! `wt step tether` — run a command and guarantee its whole process tree dies.
//!
//! `tether -- CMD…` starts CMD in a new process group and supervises it. The
//! whole tree is torn down when CMD exits on its own, or the worktree the
//! command runs in is removed.
//!
//! The process group is the point. `npm run dev` spawns an esbuild
//! `--service` sidecar that does not listen on the dev-server port; a port- or
//! parent-based kill misses it. Putting CMD in its own group at spawn keeps
//! every descendant reachable for one teardown call.
//!
//! Removal detection is a poll, not a kqueue/inotify watch: a `symlink_metadata`
//! is portable, has no arm-time race, behaves identically on every
//! platform, and registers no filesystem watcher — the proliferation of which
//! is the very problem this command exists to avoid. The 250ms interval bounds
//! teardown latency for an already-orphaned server, which no one observes.
//!
//! The directory alone is not proof that the worktree is there. Removal renames
//! it away while the server still runs, and a server that writes a cache by
//! absolute path (Vite's `.vite`) recreates the directory before the next poll,
//! as a script that adds the worktree again does. So on Unix the poll compares
//! the directory's device and inode with those it started with. The supervisor's
//! own working directory keeps that inode from being used again. Windows has
//! neither in std, so there the poll also watches the worktree's `.git`, which a
//! server doesn't recreate.
//!
//! Fire and forget: no stop command, no rendezvous file, no `pre-remove` hook.
//! State lives only in this supervisor process, which dies with CMD.
//!
//! Platform teardown differs. Unix sweeps the process group with a bounded
//! `SIGTERM` → `SIGKILL` escalation (`killpg`), which still reaches a child
//! that reparented to PID 1 after CMD exited. Windows has no killable process
//! group, so `taskkill /T /F` terminates CMD's process tree; it reaches every
//! descendant while CMD is alive (the dominant "worktree removed while the
//! server runs" case), but a child that detaches *after* CMD self-exits can
//! outlive it — Windows neither reparents to a single init nor offers a pgid.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use worktrunk::shell_exec::Cmd;
use worktrunk::trace::CommandTrace;

/// How often the reaper re-checks whether the worktree still exists. Teardown
/// of an already-orphaned server within this bound is imperceptible next to a
/// dev server's own startup.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Run `command` supervised; tear its whole process tree down when the command
/// exits or its worktree is removed.
///
/// `working_dir` is the global `-C <path>` flag — applied as the child's
/// current directory so the tethered command can run from a subdirectory (a
/// dev server in `frontend/`, Astro in `docs/`), the same way `-C` works for
/// custom subcommands. The reaper still watches the captured cwd (the worktree
/// root), not `working_dir`, so a relative `-C docs` server is still torn down
/// when the worktree is removed.
pub(crate) fn step_tether(command: &[String], working_dir: Option<&Path>) -> Result<()> {
    // post-start hooks run with cwd at the worktree root; capture it now so
    // the reaper can notice the worktree being removed. `None` (cwd
    // unavailable) degrades to "tear down only on the command's own exit",
    // never a false teardown. Captured before applying `-C` to the child so
    // the reaper watches the worktree root even when the command runs in a
    // subdirectory.
    let worktree = std::env::current_dir().and_then(WatchedDir::new).ok();

    // Direct exec, no implicit shell, same as `wt step for-each`.
    let mut cmd = Cmd::new(&command[0]).args(&command[1..]);
    if let Some(dir) = working_dir {
        cmd = cmd.current_dir(dir);
    }
    let mut cmd = cmd.into_command()?;
    set_new_process_group(&mut cmd);
    // The supervised command is in a different process group, so terminal
    // Ctrl-C reaches this supervisor alone. Hold a foreground signal lease
    // while it runs; the reaper observes cancellation and sweeps its group.
    #[cfg(unix)]
    let signals = worktrunk::signal_forwarder::ForegroundSignals::install(
        worktrunk::shell_exec::TerminalInterrupt::Cancels,
    )?;
    let mut trace = CommandTrace::new(None, &command.join(" "));
    #[cfg(unix)]
    let spawned = signals.spawn(&mut cmd);
    #[cfg(windows)]
    let spawned = worktrunk::shell_exec::spawn_shared_child(&mut cmd).map_err(anyhow::Error::from);
    let child = match spawned {
        Ok(child) => child,
        Err(e) => {
            trace.fail(e.as_ref());
            return Err(e).with_context(|| format!("spawn tethered command: {}", command[0]));
        }
    };
    let child = Arc::new(child);
    let id = child.id();

    // Reaper: polls for worktree removal or command interruption, then kills
    // the tree so the supervised child exits and `wait` returns. It records
    // the teardown first, so the status of a command it killed is not
    // mistaken for the command failing.
    let torn_down = Arc::new(AtomicBool::new(false));
    if worktree.is_some() || cfg!(unix) {
        let torn_down = Arc::clone(&torn_down);
        std::thread::spawn(move || {
            while !worktree.as_ref().is_some_and(WatchedDir::is_gone) && !interrupted() {
                std::thread::sleep(POLL_INTERVAL);
            }
            torn_down.store(true, Ordering::SeqCst);
            kill_process_tree(id);
        });
    }

    // Block until the child exits — killed by the reaper, or on its own.
    #[cfg(unix)]
    let wait_result = signals
        .wait(&child)
        .map(|outcome| (outcome.status, outcome.cancellation));
    #[cfg(windows)]
    let wait_result = child.wait().map(|status| (status, None));
    match &wait_result {
        Ok((status, _)) => trace.complete(status.success()),
        Err(e) => trace.fail(e),
    }

    // Final sweep: on a self-exit, descendants may still be running (Unix:
    // reparented but in this pgid; Windows: while the tree is intact). On a
    // reaper-driven teardown the tree is already gone and this is a no-op.
    kill_process_tree(id);

    // A reaper still sleeping between polls (the command self-exited) dies
    // with this process when it returns.
    let (status, cancellation) = wait_result.context("Failed to wait for tethered command")?;
    if let Some(signal) = cancellation {
        return Err(worktrunk::git::WorktrunkError::Interrupted { signal }.into());
    }
    // Teardown on worktree removal is tether's normal job; only a command
    // that exits on its own reports its status.
    if !status.success() && !torn_down.load(Ordering::SeqCst) {
        return Err(worktrunk::git::WorktrunkError::from_child_status(&status, None).into());
    }
    Ok(())
}

#[cfg(unix)]
fn interrupted() -> bool {
    worktrunk::signal_forwarder::operation_interrupt_signal().is_some()
}

#[cfg(windows)]
fn interrupted() -> bool {
    false
}

/// The directory `tether` started in, with what tells it from another one that
/// is at the same path later.
struct WatchedDir {
    path: PathBuf,
    /// Device and inode.
    #[cfg(unix)]
    id: (u64, u64),
    /// The `.git` of the worktree holding the directory, if it is in one.
    #[cfg(windows)]
    git_entry: Option<PathBuf>,
}

impl WatchedDir {
    #[cfg(unix)]
    fn new(path: PathBuf) -> std::io::Result<Self> {
        let id = file_id(&path)?;
        Ok(Self { path, id })
    }

    #[cfg(windows)]
    fn new(path: PathBuf) -> std::io::Result<Self> {
        let git_entry = path
            .ancestors()
            .map(|ancestor| ancestor.join(".git"))
            .find(|entry| entry.exists());
        Ok(Self { path, git_entry })
    }

    /// Whether the worktree was removed. Of the errors only `NotFound` says so;
    /// a transient one (`EACCES`, `EIO`) keeps the reaper waiting rather than
    /// tearing down a live server.
    #[cfg(unix)]
    fn is_gone(&self) -> bool {
        match file_id(&self.path) {
            Ok(id) => id != self.id,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
    }

    #[cfg(windows)]
    fn is_gone(&self) -> bool {
        std::iter::once(&self.path)
            .chain(&self.git_entry)
            .any(|path| {
                matches!(
                    path.symlink_metadata(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound
                )
            })
    }
}

#[cfg(unix)]
fn file_id(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let metadata = path.symlink_metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

/// Put the child at the head of a new process group so a single teardown call
/// reaches every descendant, including ones that reparent away.
#[cfg(unix)]
fn set_new_process_group(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    // POSIX `setpgid(0, 0)`: the child's pid is the new group's id, so
    // `child.id()` is the pgid. Children that do not re-`setpgid` (node,
    // Vite, the esbuild sidecar) stay in the group. Timeout-bounded captures
    // use the same ownership (`shell_exec.rs`).
    cmd.process_group(0);
}

#[cfg(windows)]
fn set_new_process_group(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;

    // CREATE_NEW_PROCESS_GROUP (0x00000200): the child leads a new process
    // group. Windows has no killable group like a Unix pgid, but the new
    // group still detaches CMD from the parent's console so its tree can be
    // terminated as a unit. Same flag `commands/process.rs` uses.
    cmd.creation_flags(0x0000_0200);
}

/// Tear down the whole tree rooted at the supervised child.
#[cfg(unix)]
fn kill_process_tree(pid: u32) {
    // `process_group(0)` made the child its own group leader, so the pid is
    // the pgid. The bounded TERM → KILL escalation reaches every member,
    // including a child that reparented to PID 1 after the leader exited.
    worktrunk::shell_exec::terminate_process_group(pid as i32);
}

#[cfg(windows)]
fn kill_process_tree(pid: u32) {
    // No killable process group on Windows; `taskkill /T` terminates the
    // process and its child tree, `/F` forces. Best-effort: the pid may
    // already be gone (self-exit) or have left detached children.
    let _ = Cmd::new("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .into_command()
        .and_then(|mut command| {
            command
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            worktrunk::shell_exec::spawn(&mut command)
        })
        .and_then(|mut child| child.wait());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_tether_spawn_failure_resolves_trace() {
        // A non-existent program fails at spawn, before the reaper thread is
        // started — exercising the `trace.fail` arm. (The success path, where
        // the child runs and is reaped, is covered by the `step_tether`
        // integration tests.)
        let err = step_tether(&["worktrunk-nonexistent-binary-7f3a9b2c".to_string()], None)
            .expect_err("spawning a missing binary should fail");
        assert!(
            err.to_string().contains("spawn tethered command"),
            "expected spawn-failure context, got: {err}"
        );
    }
}
