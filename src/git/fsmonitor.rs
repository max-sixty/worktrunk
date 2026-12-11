//! Identify and reap orphaned `git fsmonitor--daemon` processes.
//!
//! Git's builtin fsmonitor (`core.fsmonitor=true`) starts one
//! `git fsmonitor--daemon` per worktree. Each daemon owns a Unix domain socket
//! at `<git-dir-for-worktree>/fsmonitor--daemon.ipc`. The daemon is a stateless
//! filesystem-watch cache: if its worktree is gone, git will never talk to it
//! or respawn it, and it will live until the machine reboots. Daemons leak
//! whenever a worktree is destroyed by a path that bypasses `wt remove`'s
//! `git fsmonitor--daemon stop` call — plain `git worktree remove`, manual
//! `rm -rf`, or a crashed `wt`.
//!
//! This module is the defense-in-depth sweep: it finds daemons that are
//! *provably* orphaned and terminates them. It rides the existing repo-wide
//! internal cleanup op (the same opportunistic cadence as the stale-trash
//! sweep), runs after primary user output, and is strictly best-effort —
//! every failure path logs at debug level and continues. It never fails or
//! materially slows the operation it rides on.
//!
//! # Data-safety contract
//!
//! A daemon is reaped only when it is provably not serving any live worktree.
//! Two classes qualify, both identified through the IPC socket alone (never by
//! matching process names broadly):
//!
//! 1. **Unresolvable socket, no live git-dir** — `lsof` reports the socket as
//!    the bare name `fsmonitor--daemon.ipc` with no directory, and none of the
//!    directories the daemon holds open is a git-dir still on disk. The bare
//!    name appears when the socket's git-dir was deleted, and also when the
//!    socket path is longer than `sun_path` (104 bytes on macOS): Git then
//!    changes into the git-dir and binds the basename (`unix_sockaddr_init`
//!    in Git's `unix-socket.c`). On macOS the daemon holds open `DIR`
//!    descriptors on its worktree and git-dir, so a bare-name daemon is
//!    spared when a deepest held directory still exists as the same inode and
//!    holds an IPC socket, directly or in its `.git` (see
//!    `holds_live_git_dir`). One whose held directories can't be read is
//!    spared too. The rest are reaped repo-agnostically — this is the class
//!    behind large machine-wide accumulations.
//! 2. **Resolved, but not a live worktree of this repo** — the socket resolves
//!    to `<git-dir>/fsmonitor--daemon.ipc` where `<git-dir>` is one this repo's
//!    worktrees use (the git-common-dir itself, or `<common-dir>/worktrees/<name>`)
//!    but is not the git-dir of any live (non-prunable, on-disk) worktree. This
//!    is a worktree that was removed while its git metadata lingered (e.g. a
//!    not-yet-pruned `prunable` entry). Other git-dirs nested in the common
//!    dir, such as a submodule's `<common-dir>/modules/<name>`, belong to
//!    repositories `git worktree list` never reports, so they are spared. Class 2
//!    requires a trustworthy live-worktree set: if `git worktree list` fails,
//!    the set is unknowable and class 2 is skipped entirely, so a transient
//!    git failure can never escalate to reaping a live worktree's daemon.
//!    Only class 1, which holds regardless of the live set, survives that.
//!
//! A daemon whose socket resolves to a *live* worktree's git-dir is NEVER
//! reaped, even if it appears wedged. Killing a live worktree's daemon
//! implicitly is out of scope by design (no implicit destructive side
//! effects); the residual wedged-but-live case is handled by the user via the
//! documented manual workaround.
//!
//! # Signal discipline
//!
//! Orphans get `SIGTERM`, then a single bounded poll budget
//! (`REAP_KILL_DEADLINE`) for them to exit, then `SIGKILL` for any
//! survivor. The wait is always bounded — never indefinite.
//!
//! # Platform
//!
//! Unix only. The daemon uses a named pipe on Windows (not a socket), and
//! `lsof` is not the discovery tool there; the reap is a no-op on Windows
//! rather than guessing. The public entry point compiles on all platforms so
//! callers need no `cfg`; the Unix-specific machinery is gated internally.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::Repository;
#[cfg(doc)]
use super::WorkingTree;

/// Basename of every fsmonitor IPC socket. Also the exact string `lsof`
/// prints when the socket's directory has been deleted, or when the socket was
/// bound by its basename because its full path exceeds `sun_path`.
pub(crate) const IPC_SOCKET_NAME: &str = "fsmonitor--daemon.ipc";

/// How long to wait for `SIGTERM`'d daemons to exit before escalating to
/// `SIGKILL`. Bounded so the sweep can never stall `wt`. Daemons are wedged
/// in their IPC handling, not in signal handling, so they almost always die
/// on `SIGTERM` well within this budget; the `SIGKILL` tail only fires for a
/// daemon that ignores `SIGTERM`.
///
/// Shared with [`crate::git::remove`]'s `force_kill_fsmonitor_via_socket` so
/// both fsmonitor-stop paths apply the same grace window.
#[cfg(unix)]
pub(crate) const REAP_KILL_DEADLINE: std::time::Duration = std::time::Duration::from_millis(1500);

/// One running fsmonitor daemon: its PID and the IPC socket path `lsof`
/// reported for it. `socket` is [`None`] when `lsof` printed the bare,
/// unresolvable socket name (orphan class 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonProcess {
    pub pid: u32,
    pub socket: Option<PathBuf>,
}

/// Abstraction over process signalling so the SIGTERM→wait→SIGKILL escalation
/// is unit-testable without spawning real daemons.
pub trait ProcessSignaller {
    /// Send `SIGTERM` to `pid`. Best-effort; errors are swallowed by the
    /// caller (the process may already be gone).
    fn term(&self, pid: u32);
    /// Send `SIGKILL` to `pid`.
    fn kill(&self, pid: u32);
    /// Whether `pid` is still alive.
    fn is_alive(&self, pid: u32) -> bool;
}

/// Extract the IPC socket path from `lsof -F n` output for a single daemon
/// PID.
///
/// `lsof -a -p <pid> -U -F n` prints one record per field-prefixed line. Unix
/// socket name lines start with `n`; connected-pair endpoints look like
/// `n->0x…` and are skipped. The fsmonitor socket line is the one whose name
/// ends in `IPC_SOCKET_NAME`.
///
/// Returns:
/// - `Some(path)` for a resolved socket path (an absolute path ending in the
///   socket name).
/// - `None` when the only match is the bare, directory-less socket name: an
///   orphan whose git-dir was deleted, or a live daemon whose socket path was
///   too long to bind directly. `holds_live_git_dir` tells the two apart.
///
/// A daemon with no fsmonitor socket line at all also yields `None`; the
/// caller (`daemon_from_lsof_stdout`) checks for the socket name first and
/// drops such processes rather than reaching this ambiguity.
pub fn parse_lsof_socket_path(lsof_stdout: &str) -> Option<PathBuf> {
    for line in lsof_stdout.lines() {
        let Some(name) = line.strip_prefix('n') else {
            continue;
        };
        // Skip socket-pair endpoints ("n->0x…"); only named sockets resolve
        // to a filesystem path.
        if name.starts_with("->") {
            continue;
        }
        if name == IPC_SOCKET_NAME {
            // Bare name: the git-dir is gone, or the socket was bound by
            // basename because its path exceeds `sun_path`.
            return None;
        }
        if Path::new(name).file_name().and_then(|f| f.to_str()) == Some(IPC_SOCKET_NAME) {
            return Some(PathBuf::from(name));
        }
    }
    None
}

/// Canonicalize a resolved socket path so its git-dir compares exactly
/// against the canonicalized live-worktree git-dirs.
///
/// `lsof` prints the socket path verbatim (un-normalized), while
/// [`WorkingTree::git_dir`] canonicalizes (resolving e.g. macOS
/// `/var`→`/private/var`). Without aligning the two, a live worktree whose
/// path contains a symlink would never match the live set and its daemon
/// would be misclassified as an orphan — a data-safety violation.
///
/// Canonicalizes the git-dir (the socket's parent) and rejoins the socket
/// name. The caller only ever passes a resolved socket ending in the IPC
/// name, so it always has a parent and a file name. Any failure to resolve
/// the parent (the git-dir is gone — the orphan case) keeps the lexical
/// path: it still won't match any canonicalized live git-dir (correct: it's
/// an orphan) and git never relocates a worktree's admin dir, so the
/// repo-prefix check stays valid.
#[cfg(unix)]
fn canonicalize_socket(socket: &Path) -> PathBuf {
    match (
        socket.parent().and_then(|p| dunce::canonicalize(p).ok()),
        socket.file_name(),
    ) {
        (Some(real_parent), Some(name)) => real_parent.join(name),
        _ => socket.to_path_buf(),
    }
}

/// Derive the worktree git-dir that owns a resolved IPC socket path.
///
/// The socket always lives at `<git-dir>/fsmonitor--daemon.ipc`, so the
/// git-dir is simply the socket's parent. Returns `None` if the path has no
/// parent (it never should — a resolved socket path is always absolute).
pub fn socket_path_to_git_dir(socket: &Path) -> Option<PathBuf> {
    socket.parent().map(Path::to_path_buf)
}

/// Select the PIDs of daemons that are provably orphaned.
///
/// This is the data-safety core. A daemon is selected only when:
///
/// - its socket is unresolvable (`socket == None`) — the caller has already
///   dropped bare-name daemons that hold a live git-dir open (see
///   `enumerate_daemons`), so the rest are orphan class 1; or
/// - `live_git_dirs` is `Some` *and* the socket's git-dir is `repo_common_dir`
///   or `repo_common_dir/worktrees/<name>` *and* is not in that set (orphan
///   class 2).
///
/// `live_git_dirs` is `None` when the live-worktree set is unknowable (the
/// `git worktree list` underlying it failed). Class 2 is then **disabled
/// entirely** — only the provably-safe unresolvable class is reaped. Treating
/// an unknowable set as empty would reap every resolved-socket daemon under
/// the repo, including live worktrees', violating the invariant that a daemon
/// serving a live worktree is never reaped.
///
/// A daemon whose git-dir is in the live set is never selected. A daemon whose
/// resolved git-dir is neither `repo_common_dir` nor a direct child of its
/// `worktrees/` directory belongs to another repository (elsewhere on disk, or
/// a submodule nested under `modules/`) and is left for that repository's own
/// sweep; only the unresolvable class is
/// reaped repo-agnostically, because it cannot be attributed to — or endanger
/// — any live worktree.
///
/// All path inputs are expected pre-canonicalized by the caller so equality
/// comparisons are exact.
pub fn classify_orphans(
    daemons: &[DaemonProcess],
    live_git_dirs: Option<&HashSet<PathBuf>>,
    repo_common_dir: &Path,
) -> Vec<u32> {
    let linked_git_dirs = repo_common_dir.join("worktrees");
    daemons
        .iter()
        .filter(|d| match &d.socket {
            None => true,
            Some(socket) => match (live_git_dirs, socket_path_to_git_dir(socket)) {
                (Some(live), Some(git_dir)) => {
                    let owned_by_repo = git_dir == repo_common_dir
                        || git_dir.parent() == Some(linked_git_dirs.as_path());
                    owned_by_repo && !live.contains(&git_dir)
                }
                // Unknowable live set, or a socket with no parent: never a
                // class-2 orphan — leave it for a run with a trustworthy set.
                _ => false,
            },
        })
        .map(|d| d.pid)
        .collect()
}

/// `SIGTERM` every PID, wait up to [`REAP_KILL_DEADLINE`] for them to exit,
/// then `SIGKILL` any survivor.
///
/// The poll loop returns early as soon as every PID is gone, so the deadline
/// is only reached when a daemon ignores `SIGTERM`. Returns the count of
/// daemons confirmed gone (terminated or already absent).
#[cfg(unix)]
pub(crate) fn escalate_terminate<S: ProcessSignaller>(
    signaller: &S,
    pids: &[u32],
    deadline: std::time::Duration,
) -> usize {
    if pids.is_empty() {
        return 0;
    }
    for &pid in pids {
        signaller.term(pid);
    }

    let poll = std::time::Duration::from_millis(50);
    let start = std::time::Instant::now();
    loop {
        if pids.iter().all(|&pid| !signaller.is_alive(pid)) {
            return pids.len();
        }
        if start.elapsed() >= deadline {
            break;
        }
        std::thread::sleep(poll);
    }

    let mut gone = 0;
    for &pid in pids {
        if signaller.is_alive(pid) {
            signaller.kill(pid);
        }
        if !signaller.is_alive(pid) {
            gone += 1;
        }
    }
    gone
}

/// Real signal delivery via `nix`, used in production.
#[cfg(unix)]
pub(crate) struct NixSignaller;

#[cfg(unix)]
impl ProcessSignaller for NixSignaller {
    fn term(&self, pid: u32) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGTERM,
        );
    }

    fn kill(&self, pid: u32) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
    }

    fn is_alive(&self, pid: u32) -> bool {
        // Signal 0 (`None`) performs existence/permission checking without
        // delivering a signal: `Ok` or `EPERM` means the process exists;
        // `ESRCH` means it doesn't.
        match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None) {
            Ok(()) => true,
            Err(nix::errno::Errno::EPERM) => true,
            Err(_) => false,
        }
    }
}

/// Enumerate running `git fsmonitor--daemon` processes and resolve each one's
/// IPC socket via `lsof`.
///
/// `pgrep -f 'git fsmonitor--daemon'` lists candidate PIDs; a single `lsof`
/// call resolves all of their Unix sockets at once. Both run through
/// [`crate::shell_exec::Cmd`] with a short timeout. Any failure (tool missing,
/// unparsable output) is treated as "no daemons" — the sweep is best-effort.
///
/// # Why one batched `lsof`
///
/// `lsof -p` accepts a comma-separated PID list and emits `-F` records grouped
/// under a `p<pid>` line per process, so N daemons cost one process spawn
/// instead of N. This matters because the candidate set is MACHINE-wide, not
/// repo-scoped: a machine with many worktrees accumulates a daemon per repo
/// ever touched (100+ is routine), and every `wt remove` paid one spawn each.
/// The cost was superlinear in practice, not merely linear — a fork storm
/// makes macOS `syspolicyd`/`XProtect` assess each new image under contention,
/// which inflates per-spawn cost for every other spawn on the box, sweeps
/// included. Idle, a spawn is ~2 ms; under a storm of them, ~50 ms.
#[cfg(unix)]
fn enumerate_daemons() -> Vec<DaemonProcess> {
    use crate::shell_exec::Cmd;

    let _span = crate::trace::Span::new("enumerate-fsmonitor-daemons");
    let timeout = std::time::Duration::from_secs(5);

    let Ok(output) = Cmd::new("pgrep")
        .args(["-f", "git fsmonitor--daemon"])
        .timeout(timeout)
        .run()
    else {
        return Vec::new();
    };
    // pgrep exits 1 when nothing matched — that is the common, healthy case.
    if !output.status.success() {
        return Vec::new();
    }
    let pids: Vec<u32> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect();
    if pids.is_empty() {
        return Vec::new();
    }
    // The candidate count scales with the MACHINE-wide daemon population, not
    // this repo — surface it so a slow sweep is explainable from the trace.
    tracing::debug!(
        count = pids.len(),
        "fsmonitor sweep: resolving sockets for {} daemon(s) via one lsof",
        pids.len()
    );

    let pid_list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let Ok(out) = Cmd::new("lsof")
        .args(["-a", "-p", &pid_list, "-U", "-F", "pn"])
        .timeout(timeout)
        .run()
    else {
        return Vec::new();
    };
    // Deliberately NOT gated on exit status. `lsof` exits non-zero when ANY
    // requested PID has vanished mid-scan, while still printing full records
    // for every PID that survived. Treating that as failure would drop the
    // whole sweep whenever one daemon happened to exit — the common case on a
    // busy machine. Vanished PIDs simply emit no record and are never
    // classified, which is the same outcome the per-PID path produced.
    let daemons = daemons_from_batched_lsof(&String::from_utf8_lossy(&out.stdout));
    drop_live_bare_socket_daemons(daemons, timeout)
}

/// Remove bare-socket daemons that still hold a live git-dir open.
///
/// A bare `fsmonitor--daemon.ipc` name doesn't prove the git-dir is gone: a
/// socket path longer than `sun_path` is bound by basename too, and `lsof`
/// reports it the same way. Those daemons' open `DIR` descriptors still name
/// their worktree and git-dir, so one more batched `lsof` over just the
/// bare-socket PIDs decides each. It runs only when a bare-socket daemon
/// exists, so the common sweep stays at one `lsof` spawn.
///
/// Fails closed toward sparing. A PID this `lsof` reports no numbered `DIR`
/// descriptor for is kept out of the reap: the call failed or printed
/// nothing, the PID vanished or couldn't be inspected, or the daemon watches
/// through a backend that holds no directories open (Linux inotify). A macOS
/// orphan still holds its ancestor chain open, so it is judged by
/// `holds_live_git_dir`.
#[cfg(unix)]
fn drop_live_bare_socket_daemons(
    daemons: Vec<DaemonProcess>,
    timeout: std::time::Duration,
) -> Vec<DaemonProcess> {
    use crate::shell_exec::Cmd;

    let bare: Vec<String> = daemons
        .iter()
        .filter(|d| d.socket.is_none())
        .map(|d| d.pid.to_string())
        .collect();
    if bare.is_empty() {
        return daemons;
    }
    // `None` when this `lsof` can't run; every bare-socket daemon is spared,
    // as is any PID it reports no numbered `DIR` descriptor for.
    let held = Cmd::new("lsof")
        .args(["-p", &bare.join(","), "-F", "pftin"])
        .timeout(timeout)
        .run()
        .inspect_err(|e| tracing::debug!(error = %e, "fsmonitor sweep: lsof for held dirs failed"))
        .ok()
        .map(|out| held_dirs_from_batched_lsof(&String::from_utf8_lossy(&out.stdout)));
    tracing::debug!(
        "fsmonitor sweep: held directories read for {} of {} bare-socket daemon(s)",
        held.as_ref().map_or(0, |held| held.len()),
        bare.len()
    );
    daemons
        .into_iter()
        .filter(|d| {
            let spare = d.socket.is_none()
                && held.as_ref().is_none_or(|held| {
                    held.get(&d.pid)
                        .is_none_or(|dirs| holds_live_git_dir(dirs))
                });
            if spare {
                tracing::debug!(
                    pid = d.pid,
                    "fsmonitor sweep: sparing bare-socket daemon {} whose git-dir is live or unknown",
                    d.pid
                );
            }
            !spare
        })
        .collect()
}

/// A directory a daemon holds open through a numbered descriptor, as
/// `lsof -F pftin` reports it.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct HeldDir {
    path: PathBuf,
    inode: u64,
}

/// Group the numbered-descriptor `DIR` entries of batched `lsof -F pftin`
/// output by PID.
///
/// `lsof -F` opens each process with `p<pid>` and each file with `f<fd>`,
/// followed by that file's `t` (type), `i` (inode) and `n` (name) fields.
/// Only numbered descriptors count: `cwd` and `rtd` name the process's
/// working and root directories, not anything it watches.
#[cfg(unix)]
fn held_dirs_from_batched_lsof(stdout: &str) -> std::collections::HashMap<u32, Vec<HeldDir>> {
    #[derive(Default)]
    struct File {
        numbered: bool,
        is_dir: bool,
        inode: Option<u64>,
        name: Option<String>,
    }
    fn close(
        map: &mut std::collections::HashMap<u32, Vec<HeldDir>>,
        pid: Option<u32>,
        file: Option<File>,
    ) {
        if let (Some(pid), Some(f)) = (pid, file)
            && f.numbered
            && f.is_dir
            && let (Some(inode), Some(name)) = (f.inode, f.name)
        {
            map.entry(pid).or_default().push(HeldDir {
                path: PathBuf::from(name),
                inode,
            });
        }
    }

    let mut map = std::collections::HashMap::new();
    let mut pid: Option<u32> = None;
    let mut file: Option<File> = None;
    for line in stdout.lines() {
        let Some(tag) = line.chars().next() else {
            continue;
        };
        let value = &line[tag.len_utf8()..];
        match tag {
            'p' => {
                close(&mut map, pid, file.take());
                pid = value.trim().parse().ok();
            }
            'f' => {
                close(&mut map, pid, file.take());
                file = Some(File {
                    numbered: value.parse::<u32>().is_ok(),
                    ..File::default()
                });
            }
            't' => {
                if let Some(f) = file.as_mut() {
                    f.is_dir = value == "DIR";
                }
            }
            'i' => {
                if let Some(f) = file.as_mut() {
                    f.inode = value.parse().ok();
                }
            }
            'n' => {
                if let Some(f) = file.as_mut() {
                    f.name = Some(value.to_string());
                }
            }
            _ => {}
        }
    }
    close(&mut map, pid, file);
    map
}

/// Whether a bare-socket daemon's held directories include its live git-dir.
///
/// On macOS the daemon holds its worktree root and each of its ancestors open.
/// A linked worktree's daemon also holds its git-dir and that git-dir's
/// ancestors; a main worktree's daemon watches only the worktree, whose `.git`
/// directory lies inside it. The deepest held directories (no other held
/// directory lies beneath them) are the candidates: the git-dir for a linked
/// worktree, the worktree root for a main one. An ancestor such as the main
/// worktree's `.git` can hold another daemon's socket and must not vouch for
/// this one.
///
/// A leaf vouches when it still exists at the reported path as the same inode
/// the daemon holds — a deleted directory, or a new one recreated at the same
/// path, fails that — and contains an IPC socket, either directly (a linked
/// worktree's git-dir) or in its `.git` directory (a main worktree root; a
/// linked worktree's `.git` is a file, so nothing resolves beneath it). macOS
/// `lsof` keeps listing a deleted git-dir under its old path, so it still
/// shadows its ancestors. If `lsof` dropped that name, an ancestor holding
/// another daemon's socket could vouch for the orphan, which fails toward
/// sparing it.
#[cfg(unix)]
fn holds_live_git_dir(dirs: &[HeldDir]) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let is_socket =
        |path: PathBuf| std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket());
    dirs.iter()
        .filter(|d| {
            !dirs
                .iter()
                .any(|other| other.path != d.path && other.path.starts_with(&d.path))
        })
        .any(|d| {
            std::fs::metadata(&d.path).is_ok_and(|m| m.is_dir() && m.ino() == d.inode)
                && (is_socket(d.path.join(IPC_SOCKET_NAME))
                    || is_socket(d.path.join(".git").join(IPC_SOCKET_NAME)))
        })
}

/// Split batched `lsof -F pn` output into per-PID records and classify each
/// via [`daemon_from_lsof_stdout`].
///
/// `lsof -F` streams field-prefixed lines; a `p<pid>` line opens a process
/// record and every line up to the next `p` line belongs to it. Splitting on
/// that boundary hands each PID exactly the output the per-PID `lsof` call
/// used to produce, so classification — and with it the whole data-safety
/// contract in the module docs — is unchanged.
///
/// A PID that produced no record (it exited between `pgrep` and `lsof`) is
/// absent from the result rather than classified as an orphan. That direction
/// matters: inventing a socket-less entry for a missing PID would make it look
/// like orphan class 1 and get an unrelated, possibly recycled PID signalled.
#[cfg(unix)]
fn daemons_from_batched_lsof(stdout: &str) -> Vec<DaemonProcess> {
    let mut daemons = Vec::new();
    let mut open: Option<(u32, String)> = None;

    for line in stdout.lines() {
        if let Some(pid_field) = line.strip_prefix('p') {
            if let Some((pid, record)) = open.take() {
                daemons.extend(daemon_from_lsof_stdout(pid, &record));
            }
            // An unparsable `p` line leaves no record open, so its lines are
            // discarded rather than misattributed to the previous PID.
            open = pid_field
                .trim()
                .parse::<u32>()
                .ok()
                .map(|pid| (pid, String::new()));
        } else if let Some((_, record)) = open.as_mut() {
            record.push_str(line);
            record.push('\n');
        }
    }
    if let Some((pid, record)) = open {
        daemons.extend(daemon_from_lsof_stdout(pid, &record));
    }
    daemons
}

/// Classify the lsof output for one PID into an [`Option<DaemonProcess>`].
///
/// `pgrep -f "git fsmonitor--daemon"` matches the full command line, so a
/// non-daemon process whose argv merely contains that string (a debugger
/// `gdb …/git fsmonitor--daemon`, a wrapper) is also enumerated as a
/// candidate. A real fsmonitor daemon always holds its IPC socket (the
/// resolved path or, on some platforms, the bare socket name), so its lsof
/// output contains [`IPC_SOCKET_NAME`]. Output that does not contain
/// [`IPC_SOCKET_NAME`] cannot belong to a daemon — return [`None`] rather
/// than misclassify as a class-1 (unresolvable-socket) orphan, which would
/// SIGTERM/SIGKILL the unrelated process during the sweep.
#[cfg(unix)]
fn daemon_from_lsof_stdout(pid: u32, stdout: &str) -> Option<DaemonProcess> {
    if !stdout.contains(IPC_SOCKET_NAME) {
        return None;
    }
    let socket = parse_lsof_socket_path(stdout).map(|s| canonicalize_socket(&s));
    Some(DaemonProcess { pid, socket })
}

/// Canonicalized git-dirs of every live (non-prunable, on-disk) worktree in
/// `repo`, or [`None`] if the worktree list itself could not be obtained.
///
/// The `Option` distinguishes "this repo has no qualifying live worktrees"
/// (empty set — every resolved-socket daemon under the repo is then a class-2
/// orphan) from "the live set is unknowable" (`None` — `git worktree list`
/// failed). The caller must NOT treat the unknowable case as an empty set: a
/// resolved-socket daemon would then be misclassified as an orphan and a live
/// worktree's daemon could be reaped. `None` disables class-2 reaping entirely
/// (see [`classify_orphans`]); only the provably-safe unresolvable-socket
/// class survives an unknowable live set.
///
/// `git_dir()` is canonicalized and process-cached, so this is cheap on the
/// `wt remove` path where the cache is already warm. A worktree whose
/// `git_dir()` resolution fails individually is dropped from the set, which
/// leaves a residual risk: that worktree's daemon then looks class-2 and
/// could be reaped despite being live. This residual is accepted, not
/// eliminated — per-worktree resolution failure is far rarer than the
/// whole-list failure that `None` already covers, and the worst case is a
/// respawnable fsmonitor cache daemon restarting on the next `git status`,
/// never user data. The whole-list failure, which would endanger every live
/// worktree at once, is the one elevated to `None`.
#[cfg(unix)]
fn live_git_dirs(repo: &Repository) -> Option<HashSet<PathBuf>> {
    let worktrees = repo.list_worktrees().ok()?;
    Some(
        worktrees
            .iter()
            .filter(|wt| !wt.is_prunable() && wt.path.exists())
            .filter_map(|wt| repo.worktree_at(&wt.path).git_dir().ok())
            .collect(),
    )
}

/// Reap orphaned fsmonitor daemons for `repo`.
///
/// Fire-and-forget defense-in-depth: enumerate daemons, classify the provably
/// orphaned ones (see the module docstring's data-safety contract), and
/// escalate `SIGTERM`→`SIGKILL` with a bounded wait. Best-effort throughout;
/// any failure logs at debug level and returns. No-op on non-Unix.
///
/// Call after primary user output so the bounded wait can never delay a
/// user-visible message.
pub fn reap_orphan_fsmonitor_daemons(repo: &Repository) {
    #[cfg(unix)]
    {
        let daemons = enumerate_daemons();
        if daemons.is_empty() {
            return;
        }

        let live = live_git_dirs(repo);
        let common_dir = dunce::canonicalize(repo.git_common_dir())
            .unwrap_or_else(|_| repo.git_common_dir().to_path_buf());

        let orphans = classify_orphans(&daemons, live.as_ref(), &common_dir);
        if orphans.is_empty() {
            return;
        }

        tracing::debug!(
            count = orphans.len(),
            "Reaping {} orphaned fsmonitor daemon(s): {:?}",
            orphans.len(),
            orphans
        );
        let gone = escalate_terminate(&NixSignaller, &orphans, REAP_KILL_DEADLINE);
        tracing::debug!(
            gone = %gone,
            count = orphans.len(),
            "Orphaned fsmonitor reap: {gone}/{} terminated",
            orphans.len()
        );
    }
    #[cfg(not(unix))]
    {
        let _ = repo;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Only the Unix-gated FakeSignaller uses these.
    #[cfg(unix)]
    use std::cell::RefCell;
    #[cfg(unix)]
    use std::collections::HashMap;

    #[test]
    fn parses_resolved_socket_path() {
        let lsof = "p10033\nf21\nn->0x62fc003fda86ee70\nf24\nn/Users/me/repo/.git/worktrees/repo.feat/fsmonitor--daemon.ipc\n";
        assert_eq!(
            parse_lsof_socket_path(lsof),
            Some(PathBuf::from(
                "/Users/me/repo/.git/worktrees/repo.feat/fsmonitor--daemon.ipc"
            ))
        );
    }

    #[test]
    fn bare_socket_name_is_unresolvable() {
        // A deleted worktree's directory is gone, so lsof prints just the
        // basename — this must classify as unresolvable (orphan class 1).
        let lsof = "p10311\nf24\nnfsmonitor--daemon.ipc\n";
        assert_eq!(parse_lsof_socket_path(lsof), None);
    }

    #[test]
    fn no_fsmonitor_socket_yields_none() {
        let lsof = "p999\nf3\nn->0xdead\nf4\nn->0xbeef\n";
        assert_eq!(parse_lsof_socket_path(lsof), None);
    }

    /// Verbatim `lsof -a -p <pids> -U -F pn` output shape (macOS 26, lsof
    /// 4.99.5): each process opens with `p<pid>`, then `f`/`n` pairs. Covers
    /// all three classifications in one batch — a resolved socket, a bare
    /// name (orphan class 1), and a `pgrep` false positive holding no
    /// fsmonitor socket at all.
    #[cfg(unix)]
    #[test]
    fn batched_lsof_splits_records_per_pid() {
        let batched = concat!(
            "p2337\n",
            "f15\n",
            "n->0xf3491abb08452a68\n",
            "f18\n",
            "n/Users/me/repo/.git/fsmonitor--daemon.ipc\n",
            "p2497\n",
            "f24\n",
            "nfsmonitor--daemon.ipc\n",
            "p3068\n",
            "f3\n",
            "n->0xdeadbeef\n",
        );
        let daemons = daemons_from_batched_lsof(batched);
        assert_eq!(
            daemons,
            vec![
                DaemonProcess {
                    pid: 2337,
                    socket: Some(PathBuf::from("/Users/me/repo/.git/fsmonitor--daemon.ipc")),
                },
                // Bare name → unresolvable socket, orphan class 1.
                DaemonProcess {
                    pid: 2497,
                    socket: None,
                },
                // pid 3068 holds no fsmonitor socket → not a daemon, dropped
                // rather than misclassified as class 1.
            ],
            "each p-record must classify exactly as the per-PID call did"
        );
    }

    /// A PID that exits between `pgrep` and `lsof` emits no record at all.
    /// It must be absent from the result — never synthesized as a
    /// socket-less entry, which would read as orphan class 1 and signal a
    /// PID that no longer belongs to the daemon we enumerated.
    #[cfg(unix)]
    #[test]
    fn batched_lsof_omits_pids_that_produced_no_record() {
        let batched = "p2337\nf18\nn/Users/me/repo/.git/fsmonitor--daemon.ipc\n";
        let daemons = daemons_from_batched_lsof(batched);
        assert_eq!(daemons.len(), 1);
        assert_eq!(daemons[0].pid, 2337);
    }

    #[cfg(unix)]
    #[test]
    fn batched_lsof_handles_empty_output() {
        // Every requested PID vanished: lsof exits non-zero with no stdout.
        // The sweep must find nothing rather than panic or invent orphans.
        assert!(daemons_from_batched_lsof("").is_empty());
    }

    /// Socket lines with no parsable `p` line above them — leading output, or
    /// output under a `p` line that isn't a number — belong to no record.
    /// Attaching them to a neighbour would fabricate a class-1 orphan out of
    /// pid 301, whose own record holds only a socket-pair endpoint. Parsing
    /// resumes at the next valid `p` line, so pid 400 still classifies.
    #[cfg(unix)]
    #[test]
    fn batched_lsof_drops_lines_outside_a_parsable_record() {
        let batched = concat!(
            "nfsmonitor--daemon.ipc\n",
            "p301\n",
            "f21\n",
            "n->0x1\n",
            "pBAD\n",
            "nfsmonitor--daemon.ipc\n",
            "p400\n",
            "n/repo/.git/worktrees/b/fsmonitor--daemon.ipc\n",
        );
        let daemons = daemons_from_batched_lsof(batched);
        assert_eq!(daemons.len(), 1);
        assert_eq!(daemons[0].pid, 400);
    }

    #[cfg(unix)]
    #[test]
    fn canonicalize_socket_resolves_symlinked_git_dir_and_falls_back_when_gone() {
        let tmp = crate::testing::tempdir().unwrap();
        let real = tmp.path().join("real-gitdir");
        std::fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link-gitdir");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        // Existing (symlinked) git-dir: parent resolves to the real path so
        // the result compares equal to a canonicalized live git-dir.
        let via_link = link.join(IPC_SOCKET_NAME);
        let resolved = canonicalize_socket(&via_link);
        assert_eq!(
            resolved,
            dunce::canonicalize(&real).unwrap().join(IPC_SOCKET_NAME)
        );

        // Deleted git-dir: canonicalization fails, the lexical path is kept
        // (still won't match any live git-dir → correctly an orphan).
        let gone = tmp.path().join("deleted-gitdir").join(IPC_SOCKET_NAME);
        assert_eq!(canonicalize_socket(&gone), gone);
    }

    #[test]
    fn git_dir_is_socket_parent() {
        let socket = Path::new("/r/.git/worktrees/r.x/fsmonitor--daemon.ipc");
        assert_eq!(
            socket_path_to_git_dir(socket),
            Some(PathBuf::from("/r/.git/worktrees/r.x"))
        );
    }

    /// `pgrep -f "git fsmonitor--daemon"` is a substring match against the
    /// full command line, so a non-daemon process whose argv merely contains
    /// that string (a debugger `gdb …/git fsmonitor--daemon`, a wrapper)
    /// is also enumerated. Its `lsof` output won't reference the IPC socket
    /// — `daemon_from_lsof_stdout` must return `None` rather than
    /// misclassify it as a class-1 orphan, which would SIGTERM/SIGKILL the
    /// unrelated process during the sweep.
    #[cfg(unix)]
    #[test]
    fn daemon_from_lsof_skips_pgrep_false_positive() {
        let stdout = "p1234\nn/usr/lib/libc.so\nn/tmp/some-other.sock\nn/dev/null\n";
        assert_eq!(daemon_from_lsof_stdout(1234, stdout), None);
    }

    /// A real daemon with a resolved IPC-socket path classifies with a
    /// `Some(path)` socket; the caller then decides class-2 based on whether
    /// the worktree is live.
    #[cfg(unix)]
    #[test]
    fn daemon_from_lsof_keeps_resolved_socket() {
        let stdout = "p1234\nn/r/.git/worktrees/r.x/fsmonitor--daemon.ipc\n";
        let d = daemon_from_lsof_stdout(1234, stdout).expect("real daemon");
        assert_eq!(d.pid, 1234);
        assert!(d.socket.is_some());
    }

    /// When `lsof` reports the socket only as the bare name (no parent
    /// path), the daemon still classifies with `socket = None` — the
    /// existing class-1 "worktree-gone" reap path. The new guard must
    /// preserve this.
    #[cfg(unix)]
    #[test]
    fn daemon_from_lsof_keeps_bare_socket_name_as_class_one() {
        let stdout = "p1234\nnfsmonitor--daemon.ipc\n";
        let d = daemon_from_lsof_stdout(1234, stdout).expect("bare-name daemon");
        assert_eq!(d.pid, 1234);
        assert!(
            d.socket.is_none(),
            "bare name must remain unresolved (class 1)"
        );
    }

    /// `lsof -F pftin` shape for a bare-socket daemon (macOS, from the #5040
    /// reproduction): `cwd` and the numbered `DIR` descriptors, socket pairs,
    /// and the bare socket. Only numbered `DIR` entries are collected, per PID.
    #[cfg(unix)]
    #[test]
    fn held_dirs_collects_numbered_dir_descriptors_per_pid() {
        let batched = concat!(
            "p501\n",
            "fcwd\ntDIR\ni2\nn/Users/runner\n",
            "f4\ntDIR\ni100\nn/t/repo.long\n",
            "f5\ntDIR\ni99\nn/t\n",
            "f16\ntDIR\ni200\nn/t/repo/.git/worktrees/repo.long\n",
            "f31\ntunix\nn->0x1\n",
            "f34\ntunix\nnfsmonitor--daemon.ipc\n",
            "\n",
            "p502\n",
            // A field this parser doesn't read is skipped.
            "f4\ntDIR\nG0x1\ni300\nn/u/other\n",
        );
        let held = held_dirs_from_batched_lsof(batched);
        let paths = |pid| {
            held[&pid]
                .iter()
                .map(|d: &HeldDir| (d.path.to_str().unwrap().to_string(), d.inode))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            paths(501),
            vec![
                ("/t/repo.long".to_string(), 100),
                ("/t".to_string(), 99),
                ("/t/repo/.git/worktrees/repo.long".to_string(), 200),
            ]
        );
        assert_eq!(paths(502), vec![("/u/other".to_string(), 300)]);
    }

    #[cfg(unix)]
    fn held(path: &Path) -> HeldDir {
        use std::os::unix::fs::MetadataExt;
        HeldDir {
            path: path.to_path_buf(),
            inode: std::fs::metadata(path).unwrap().ino(),
        }
    }

    /// A leaf held directory that still exists as the same inode and holds an
    /// IPC socket vouches for the daemon; ancestors and stale paths don't.
    #[cfg(unix)]
    #[test]
    fn holds_live_git_dir_requires_a_live_leaf_with_a_socket() {
        let tmp = crate::testing::tempdir().unwrap();
        // Short names: a macOS tempdir plus the socket name must fit
        // `sun_path` for the bind.
        let common = tmp.path().join("g");
        let git_dir = common.join("w");
        std::fs::create_dir_all(&git_dir).unwrap();
        let _socket =
            std::os::unix::net::UnixListener::bind(git_dir.join(IPC_SOCKET_NAME)).unwrap();

        let live = [held(tmp.path()), held(&common), held(&git_dir)];
        assert!(holds_live_git_dir(&live));

        // Same path, different inode: the git-dir was recreated, so this
        // daemon's own directory is gone.
        let mut recreated = live.clone();
        recreated[2].inode += 1;
        assert!(!holds_live_git_dir(&recreated));

        // The deleted git-dir is still the reported leaf; the main
        // worktree's `.git` holding its own daemon's socket is an ancestor
        // and must not vouch for this one.
        let _main_socket =
            std::os::unix::net::UnixListener::bind(common.join(IPC_SOCKET_NAME)).unwrap();
        let deleted = [
            held(tmp.path()),
            held(&common),
            HeldDir {
                path: common.join("gone"),
                inode: 1,
            },
        ];
        assert!(!holds_live_git_dir(&deleted));

        // A main worktree's daemon holds only the worktree root; the socket
        // sits in its `.git` directory.
        let main_wt = tmp.path().join("m");
        std::fs::create_dir_all(main_wt.join(".git")).unwrap();
        let _main_wt_socket =
            std::os::unix::net::UnixListener::bind(main_wt.join(".git").join(IPC_SOCKET_NAME))
                .unwrap();
        assert!(holds_live_git_dir(&[held(tmp.path()), held(&main_wt)]));

        // A leaf that exists but holds no socket (a worktree root) doesn't vouch.
        let plain = tmp.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        assert!(!holds_live_git_dir(&[held(&plain)]));
    }

    fn daemon(pid: u32, socket: Option<&str>) -> DaemonProcess {
        DaemonProcess {
            pid,
            socket: socket.map(PathBuf::from),
        }
    }

    #[test]
    fn live_worktree_daemon_is_never_reaped() {
        let common = PathBuf::from("/r/.git");
        let live_git_dir = PathBuf::from("/r/.git/worktrees/r.live");
        let live: HashSet<PathBuf> = [live_git_dir.clone()].into_iter().collect();

        let daemons = vec![daemon(
            1,
            Some("/r/.git/worktrees/r.live/fsmonitor--daemon.ipc"),
        )];
        let orphans = classify_orphans(&daemons, Some(&live), &common);
        assert!(
            orphans.is_empty(),
            "a daemon mapping to a live worktree must never be selected"
        );
    }

    #[test]
    fn unknowable_live_set_spares_resolved_socket_daemons() {
        // `git worktree list` failed → live set is `None`. A resolved-socket
        // daemon under this repo (which would be a class-2 orphan with a
        // trustworthy set) must NOT be reaped: we cannot prove it isn't a
        // live worktree. Only the unresolvable class-1 daemon is reaped.
        let common = PathBuf::from("/r/.git");
        let daemons = vec![
            daemon(10, None),
            daemon(
                20,
                Some("/r/.git/worktrees/r.maybe-live/fsmonitor--daemon.ipc"),
            ),
        ];
        let orphans = classify_orphans(&daemons, None, &common);
        assert_eq!(
            orphans,
            vec![10],
            "an unknowable live set must spare every resolved-socket daemon"
        );
    }

    #[test]
    fn classifies_each_orphan_class_and_spares_others() {
        let common = PathBuf::from("/r/.git");
        let live: HashSet<PathBuf> = [PathBuf::from("/r/.git/worktrees/r.live")]
            .into_iter()
            .collect();

        let daemons = vec![
            // class 1: unresolvable socket → reap regardless of repo.
            daemon(10, None),
            // class 2: resolved, under this repo's common-dir, not live → reap.
            daemon(20, Some("/r/.git/worktrees/r.gone/fsmonitor--daemon.ipc")),
            // live worktree → spare.
            daemon(30, Some("/r/.git/worktrees/r.live/fsmonitor--daemon.ipc")),
            // resolved but belongs to a different repo → spare (left for
            // that repo's own sweep).
            daemon(40, Some("/other/.git/worktrees/o.x/fsmonitor--daemon.ipc")),
            // submodule git-dirs nest under the common dir but are separate
            // repositories that `git worktree list` never reports → spare.
            daemon(50, Some("/r/.git/modules/sub/fsmonitor--daemon.ipc")),
            daemon(
                60,
                Some("/r/.git/modules/sub/worktrees/sub.x/fsmonitor--daemon.ipc"),
            ),
        ];

        let mut orphans = classify_orphans(&daemons, Some(&live), &common);
        orphans.sort_unstable();
        assert_eq!(orphans, vec![10, 20]);
    }

    /// Programmable signaller: `survives` PIDs stay alive through `SIGTERM`
    /// and only die on `SIGKILL`; everything else dies on `SIGTERM`.
    ///
    /// `escalate_terminate` is Unix-only, so its test scaffolding is gated to
    /// match — on non-Unix the fake would be dead code.
    #[cfg(unix)]
    struct FakeSignaller {
        alive: RefCell<HashMap<u32, bool>>,
        survives_term: HashSet<u32>,
        term_calls: RefCell<Vec<u32>>,
        kill_calls: RefCell<Vec<u32>>,
    }

    #[cfg(unix)]
    impl FakeSignaller {
        fn new(pids: &[u32], survives_term: &[u32]) -> Self {
            Self {
                alive: RefCell::new(pids.iter().map(|&p| (p, true)).collect()),
                survives_term: survives_term.iter().copied().collect(),
                term_calls: RefCell::new(Vec::new()),
                kill_calls: RefCell::new(Vec::new()),
            }
        }
    }

    #[cfg(unix)]
    impl ProcessSignaller for FakeSignaller {
        fn term(&self, pid: u32) {
            self.term_calls.borrow_mut().push(pid);
            if !self.survives_term.contains(&pid) {
                self.alive.borrow_mut().insert(pid, false);
            }
        }
        fn kill(&self, pid: u32) {
            self.kill_calls.borrow_mut().push(pid);
            self.alive.borrow_mut().insert(pid, false);
        }
        fn is_alive(&self, pid: u32) -> bool {
            *self.alive.borrow().get(&pid).unwrap_or(&false)
        }
    }

    #[cfg(unix)]
    #[test]
    fn sigterm_alone_terminates_responsive_daemons() {
        let fake = FakeSignaller::new(&[1, 2], &[]);
        let gone = escalate_terminate(&fake, &[1, 2], std::time::Duration::from_millis(200));
        assert_eq!(gone, 2);
        assert_eq!(*fake.term_calls.borrow(), vec![1, 2]);
        assert!(
            fake.kill_calls.borrow().is_empty(),
            "responsive daemons must not be SIGKILL'd"
        );
    }

    #[cfg(unix)]
    #[test]
    fn escalates_to_sigkill_after_bounded_wait() {
        // PID 2 ignores SIGTERM; it must be SIGKILL'd after the deadline,
        // and the call must still return bounded.
        let fake = FakeSignaller::new(&[1, 2], &[2]);
        let start = std::time::Instant::now();
        let gone = escalate_terminate(&fake, &[1, 2], std::time::Duration::from_millis(150));
        let elapsed = start.elapsed();

        assert_eq!(gone, 2);
        assert_eq!(*fake.kill_calls.borrow(), vec![2]);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "escalation must stay bounded, took {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn empty_pid_list_is_a_noop() {
        let fake = FakeSignaller::new(&[], &[]);
        assert_eq!(
            escalate_terminate(&fake, &[], std::time::Duration::from_millis(10)),
            0
        );
        assert!(fake.term_calls.borrow().is_empty());
    }

    /// End-to-end: `NixSignaller` actually delivers `SIGTERM` and a
    /// responsive child exits from it. The `FakeSignaller` tests above cover
    /// the escalation logic; this asserts the real signal-delivery path that
    /// production calls go through.
    ///
    /// The `gone` count returned by `escalate_terminate` is not asserted on
    /// here: a SIGTERM'd *direct* child becomes a zombie until `wait()`, and
    /// `kill(pid, 0)` (the liveness probe) reports zombies as alive — so the
    /// count under-reports for this test setup. Production daemons are not
    /// children of `wt`; their parent reaps them and `is_alive` flips to
    /// false promptly, so the count is meaningful there.
    #[cfg(unix)]
    #[test]
    fn nix_signaller_terminates_responsive_child_with_sigterm() {
        use std::process::Command;

        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();

        escalate_terminate(&NixSignaller, &[pid], std::time::Duration::from_millis(500));

        // `sleep` exits on SIGTERM; it must be reaped and have a
        // signal-derived (non-success) status.
        let status = child.wait().unwrap();
        assert!(!status.success());
    }

    /// End-to-end: a child that ignores `SIGTERM` is SIGKILL'd after the
    /// bounded wait via the real `NixSignaller`.
    #[cfg(unix)]
    #[test]
    fn nix_signaller_escalates_to_sigkill_when_sigterm_ignored() {
        use std::os::unix::process::CommandExt;
        use std::process::Command;
        use std::time::Duration;

        // `trap '' TERM` makes SIGTERM a no-op; only SIGKILL can stop it. The
        // child touches `ready` *after* the trap is installed; the test waits
        // for that file so the first SIGTERM can't race trap installation
        // (which would let the child die on SIGTERM and report signal 15).
        //
        // The trap also forces the shell to fork a separate `sleep` child
        // rather than exec it, so the tree is sh → sleep. `process_group(0)`
        // makes sh a group leader (the `sleep` inherits its group) so the
        // orphaned grandchild can be reaped after sh is killed — see the group
        // SIGKILL below.
        let tmp = crate::testing::tempdir().unwrap();
        let ready = tmp.path().join("ready");
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "trap '' TERM; : > {}; sleep 30",
                ready.to_str().unwrap()
            ))
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();

        let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            assert!(
                std::time::Instant::now() < wait_deadline,
                "child never installed SIGTERM trap"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Short escalation deadline keeps the test fast; the FakeSignaller
        // tests already cover that the production `REAP_KILL_DEADLINE` value
        // flows through unchanged.
        escalate_terminate(&NixSignaller, &[pid], Duration::from_millis(200));

        // `escalate_terminate` SIGKILLs only sh's pid, orphaning the forked
        // `sleep` grandchild — reparented to init, it would linger ~30s holding
        // this test's inherited stdout/stderr, which nextest reports as a leak.
        // sh leads its own process group, so SIGKILL the whole group (negative
        // pid) to reap the grandchild before the test returns. sh is already a
        // zombie here, so this only reaches the `sleep`.
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(-(pid as i32)),
            nix::sys::signal::Signal::SIGKILL,
        );

        // Must have been SIGKILLed despite ignoring SIGTERM.
        use std::os::unix::process::ExitStatusExt;
        let status = child.wait().unwrap();
        assert_eq!(
            status.signal(),
            Some(nix::sys::signal::Signal::SIGKILL as i32)
        );
    }
}
