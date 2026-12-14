//! The `git merge-tree` probe, which records its own outcome.
//!
//! `wt list` and the picker run `git merge-tree --write-tree <target>
//! <branch>` once per row, and three columns read the result: the conflict
//! column, the integration column (is the merged tree the target's tree?) and
//! `^…±` (the lines the merged tree changes against the target). A probe that
//! has started is never signalled: a merge driver killed partway through
//! strands `.merge_file_*` files in the user's worktree (#4273). So when wt
//! exits first (leaving the picker, a `list.timeout-ms` deadline), the probe
//! outlives it. If wt were the one to record the outcome, it would be lost and
//! the next list would run the same probe again, so with a slow merge driver a
//! pair could stay unanswered indefinitely (#4585).
//!
//! The probe therefore records the outcome itself, in the `merge-tree` cache,
//! as a [`MergeTreeOutcome`] that carries everything those columns derive from
//! the merged tree. That includes `^…±`'s line counts, which need the tree
//! object, measured here while it still exists: `wt list` writes it into a
//! temporary object database that goes away after the run.
//!
//! The binary runs the probe as `wt _merge-tree-probe`, a hidden subcommand
//! that records the outcome and prints it as JSON, or relays the failing git
//! command's stderr and exit status. Decisions and invariants:
//!
//! - **Record before output.** The supervisor captures git's stdout and stderr
//!   through its own pipes, so a merge driver writing to stderr after the
//!   caller has exited cannot SIGPIPE git. The outcome is recorded before
//!   anything is printed. A write to a closed pipe is an ignored error in Rust.
//! - **Same signals as git.** The caller spawns the supervisor with
//!   `finish_once_started`, and it stays in the caller's process group, so a
//!   terminal Ctrl-C reaches both it and git, as on a direct git spawn. `main`
//!   dispatches the subcommand before it installs any signal handling, so the
//!   supervisor dies of the signal by default. A git that died of a signal is
//!   re-raised, so the caller classifies it the same way.
//! - **Cheap startup.** `main` dispatches the subcommand before config loading,
//!   repository discovery and the thread pool. The caller passes the cache
//!   directory explicitly, so the supervisor makes no git call besides the
//!   probe's own.
//! - **Opt-in.** Only the `wt` binary can run the subcommand, so it enables the
//!   supervisor with [`enable`]. Other users of the library (unit tests,
//!   benchmarks) run [`probe`] in-process.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context;

use super::{CommandError, LineDiff};
use crate::shell_exec::Cmd;

/// The hidden subcommand name `main` dispatches on.
pub const SUBCOMMAND: &str = "_merge-tree-probe";

/// What `git merge-tree --write-tree <a> <b>` found, with what `wt` derives
/// from the merged tree.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MergeTreeOutcome {
    /// `tree` is the merged tree; `diff` counts the lines it changes against
    /// `a`, or is `None` for a dirty worktree's probe, which answers only the
    /// conflict check. The tree object may no longer exist, so read `diff`
    /// rather than diffing `tree`.
    Clean {
        tree: String,
        diff: Option<LineDiff>,
    },
    Conflict,
}

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Run future probes through `wt _merge-tree-probe`. Called by the `wt` binary,
/// whose executable is the one that handles the subcommand.
pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

/// The executable to run the supervisor with, or `None` to run [`probe`]
/// in-process.
pub(crate) fn supervisor_program() -> Option<&'static Path> {
    static PROGRAM: OnceLock<Option<PathBuf>> = OnceLock::new();
    if !ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    PROGRAM
        .get_or_init(|| std::env::current_exe().ok())
        .as_deref()
}

/// Supervisor arguments, after the subcommand name: [`probe`]'s arguments.
pub(crate) fn supervisor_args(
    cache_dir: &Path,
    a: &str,
    b: &str,
    dirty_key: Option<&str>,
) -> Vec<OsString> {
    let mut args = vec![SUBCOMMAND.into(), cache_dir.into(), a.into(), b.into()];
    args.extend(dirty_key.map(OsString::from));
    args
}

/// Run `git merge-tree --write-tree <a> <b>` and, for a clean merge, measure
/// the merged tree against `a`. Records the outcome under `(a, b)` in the
/// `merge-tree` cache directory `dir`. A dirty worktree's probe commit `b` is
/// ephemeral, so its outcome is recorded under `(a, dirty_key)` instead, and
/// unmeasured. `git` builds each git command.
pub(crate) fn probe(
    git: impl Fn(&[&str]) -> Cmd,
    dir: &Path,
    a: &str,
    b: &str,
    dirty_key: Option<&str>,
) -> anyhow::Result<MergeTreeOutcome> {
    let run = |args: &[&str]| {
        git(args)
            .run()
            .with_context(|| format!("Failed to execute: git {}", args.join(" ")))
    };
    let failed = |args: &[&str], output| CommandError::from_failed_output("git", args, output);

    // Exit codes: 0 = clean, 1 = conflicts (git also uses 1 for unresolvable
    // arguments, but callers pass commit SHAs), anything else = an error.
    let merge_args = ["merge-tree", "--write-tree", a, b];
    let merge = run(&merge_args)?;
    let outcome = match merge.status.code() {
        Some(0) => {
            // The first line of stdout is the merged tree.
            let stdout = String::from_utf8_lossy(&merge.stdout);
            let tree = stdout.lines().next().unwrap_or("").trim().to_string();
            let diff = match dirty_key {
                Some(_) => None,
                None => {
                    let stat_args = super::diff::tree_shortstat_args(a, &tree);
                    let stat = run(&stat_args)?;
                    if !stat.status.success() {
                        return Err(failed(&stat_args, &stat).into());
                    }
                    Some(LineDiff::from_shortstat(&String::from_utf8_lossy(
                        &stat.stdout,
                    )))
                }
            };
            MergeTreeOutcome::Clean { tree, diff }
        }
        Some(1) => MergeTreeOutcome::Conflict,
        _ => return Err(failed(&merge_args, &merge).into()),
    };
    super::sha_cache::put_merge_tree_in(dir, a, dirty_key.unwrap_or(b), &outcome);
    Ok(outcome)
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

/// Run `wt _merge-tree-probe <cache-dir> <a> <b> [<dirty-key>]` and return the
/// process exit code. `args` excludes the subcommand name.
fn run(args: &[OsString]) -> i32 {
    let (dir, a, b, dirty_key) = match args {
        [dir, a, b] => (dir, a, b, None),
        [dir, a, b, key] => (dir, a, b, Some(key)),
        _ => {
            eprintln!("usage: wt {SUBCOMMAND} <cache-dir> <a> <b> [<dirty-key>]");
            return 2;
        }
    };
    let dirty_key = dirty_key.map_or(Some(None), |key| key.to_str().map(Some));
    let (Some(a), Some(b), Some(dirty_key)) = (a.to_str(), b.to_str(), dirty_key) else {
        eprintln!("wt {SUBCOMMAND}: commit arguments must be UTF-8");
        return 2;
    };

    // The caller set the cwd and the object-store environment; both carry over.
    match probe(
        |args| Cmd::new("git").args(args),
        Path::new(dir),
        a,
        b,
        dirty_key,
    ) {
        // The caller may be gone; a failed write is not an error.
        Ok(outcome) => {
            let mut stdout = std::io::stdout().lock();
            let _ = serde_json::to_writer(&mut stdout, &outcome);
            let _ = stdout.flush();
            0
        }
        Err(error) => {
            let Some(failed) = CommandError::find_in(&error) else {
                let _ = writeln!(std::io::stderr(), "{error:#}");
                return 128;
            };
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(failed.stderr.as_bytes());
            let _ = stderr.flush();
            exit_code(failed)
        }
    }
}

fn exit_code(failed: &CommandError) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = failed.signal {
        // Die of the same signal so the caller sees what git saw. An ignored
        // signal (Rust ignores SIGPIPE) falls through to the shell's encoding.
        if let Ok(signal) = nix::sys::signal::Signal::try_from(signal) {
            let _ = nix::sys::signal::raise(signal);
        }
        return 128 + signal;
    }
    failed.exit_code.unwrap_or(1)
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
        let failed = |raw| {
            let output = std::process::Output {
                status: std::process::ExitStatus::from_raw(raw),
                stdout: Vec::new(),
                stderr: Vec::new(),
            };
            CommandError::from_failed_output("git", &["merge-tree"], &output)
        };
        let sigpipe = nix::sys::signal::Signal::SIGPIPE as i32;
        assert_eq!(exit_code(&failed(sigpipe)), 128 + sigpipe);
        assert_eq!(exit_code(&failed(3 << 8)), 3);
    }
}
