//! The `git merge-tree` probe that records its own conflict bit.
//!
//! `wt list` and the picker run `git merge-tree --write-tree` for the
//! conflict and integration columns. A probe that has started is never
//! signalled: a merge driver killed partway through strands `.merge_file_*`
//! files in the user's worktree (#4273). So when wt exits first (leaving the
//! picker, a `list.timeout-ms` deadline), the probe outlives it. If wt were the
//! one to write the `merge-tree-conflicts` cache entry, that result would be
//! lost and the next list would run the same probe again (#4585). With a slow
//! merge driver, a pair could then stay uncached indefinitely.
//!
//! The binary therefore runs the probe as `wt _merge-tree-probe`, a hidden
//! subcommand that runs git, writes the conflict bit, then relays git's output
//! and exit status. The caller handles the result as if it had run git
//! directly.
//!
//! Decisions and invariants:
//!
//! - **Bit before output.** The supervisor captures git's stdout and stderr
//!   through its own pipes, so a merge driver writing to stderr after the
//!   caller has exited cannot SIGPIPE git. The bit is written before anything
//!   is relayed. A write to a closed pipe is an ignored error in Rust.
//! - **Same signals as git.** The caller spawns the supervisor with
//!   `finish_once_started`, and it stays in the caller's process group, so a
//!   terminal Ctrl-C reaches both it and git, as on a direct git spawn. `main`
//!   dispatches the subcommand before it installs any signal handling, so the
//!   supervisor dies of the signal by default. A git that died of a signal is
//!   re-raised, so the caller classifies it the same way.
//! - **Cheap startup.** `main` dispatches the subcommand before config loading,
//!   repository discovery and the thread pool. The caller passes the cache
//!   directory explicitly, so the supervisor makes no git call besides the
//!   probe.
//! - **Opt-in.** Only the `wt` binary can run the subcommand, so it enables the
//!   supervisor with [`enable`]. Other users of the library (unit tests,
//!   benchmarks) run git directly and write the bit after it returns.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::shell_exec::Cmd;

/// The hidden subcommand name `main` dispatches on.
pub const SUBCOMMAND: &str = "_merge-tree-probe";

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Run future probes through `wt _merge-tree-probe`. Called by the `wt` binary,
/// whose executable is the one that handles the subcommand.
pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

/// The executable to run the supervisor with, or `None` to run git directly.
pub(crate) fn supervisor_program() -> Option<&'static Path> {
    static PROGRAM: OnceLock<Option<PathBuf>> = OnceLock::new();
    if !ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    PROGRAM
        .get_or_init(|| std::env::current_exe().ok())
        .as_deref()
}

/// Supervisor arguments, after the subcommand name: the conflict-cache
/// directory, the two commits for git, and the cache key pair. The pair differs
/// from the commits for a dirty worktree, whose probe commit is ephemeral.
pub(crate) fn supervisor_args(
    cache_dir: &Path,
    a: &str,
    b: &str,
    cache_a: &str,
    cache_b: &str,
) -> Vec<OsString> {
    vec![
        SUBCOMMAND.into(),
        cache_dir.into(),
        a.into(),
        b.into(),
        cache_a.into(),
        cache_b.into(),
    ]
}

/// Run the supervisor when `argv` (including the program name) invokes it,
/// returning its exit code; `None` for any other command.
pub fn dispatch(argv: impl IntoIterator<Item = OsString>) -> Option<i32> {
    let mut argv = argv.into_iter().skip(1);
    if argv.next()? != SUBCOMMAND {
        return None;
    }
    Some(run(&argv.collect::<Vec<_>>()))
}

/// Run `wt _merge-tree-probe <cache-dir> <a> <b> <cache-a> <cache-b>` and
/// return the process exit code. `args` excludes the subcommand name.
fn run(args: &[OsString]) -> i32 {
    let [cache_dir, a, b, cache_a, cache_b] = args else {
        eprintln!("usage: wt {SUBCOMMAND} <cache-dir> <a> <b> <cache-a> <cache-b>");
        return 2;
    };
    let (Some(a), Some(b), Some(cache_a), Some(cache_b)) =
        (a.to_str(), b.to_str(), cache_a.to_str(), cache_b.to_str())
    else {
        eprintln!("wt {SUBCOMMAND}: commit arguments must be UTF-8");
        return 2;
    };

    // The caller set the cwd and the object-store environment; both carry over.
    let output = match Cmd::new("git")
        .args(["merge-tree", "--write-tree", a, b])
        .run()
    {
        Ok(output) => output,
        Err(error) => {
            eprintln!("Failed to execute: git merge-tree --write-tree {a} {b}: {error}");
            return 128;
        }
    };

    // Exit 0 = clean, 1 = conflict; anything else records nothing.
    match output.status.code() {
        Some(0) => {
            super::sha_cache::put_merge_conflicts_in(Path::new(cache_dir), cache_a, cache_b, false)
        }
        Some(1) => {
            super::sha_cache::put_merge_conflicts_in(Path::new(cache_dir), cache_a, cache_b, true)
        }
        _ => {}
    }

    // The caller may be gone; a failed relay is not an error.
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(&output.stderr);
    let _ = stderr.flush();
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(&output.stdout);
    let _ = stdout.flush();

    exit_code(output.status)
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            // Die of the same signal so the caller sees what git saw. An
            // ignored signal (Rust ignores SIGPIPE) falls through to the
            // shell's encoding.
            if let Ok(signal) = nix::sys::signal::Signal::try_from(signal) {
                let _ = nix::sys::signal::raise(signal);
            }
            return 128 + signal;
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_ignores_other_commands() {
        assert_eq!(dispatch(["wt".into(), "list".into()]), None);
        assert_eq!(dispatch(["wt".into()]), None);
    }

    /// A signal the supervisor ignores (Rust ignores SIGPIPE) can't be
    /// re-raised, so it is reported the way a shell would.
    #[cfg(unix)]
    #[test]
    fn exit_code_encodes_an_unraisable_signal() {
        use std::os::unix::process::ExitStatusExt;
        let sigpipe = nix::sys::signal::Signal::SIGPIPE as i32;
        assert_eq!(
            exit_code(std::process::ExitStatus::from_raw(sigpipe)),
            128 + sigpipe
        );
        assert_eq!(exit_code(std::process::ExitStatus::from_raw(3 << 8)), 3);
    }
}
