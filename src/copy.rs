//! Directory copying with reflink (COW) and rayon parallelism.
//!
//! On macOS, a directory the destination lacks is cloned whole, with one
//! `clonefile(2)` call (see `clone_dir`). Everything else is copied file by
//! file using `reflink_or_copy`, which uses copy-on-write clones where the
//! filesystem supports them (APFS, btrfs, XFS) and regular copies otherwise.
//!
//! All copy I/O runs on a dedicated 4-thread pool rather than the global rayon
//! pool (which is sized at 2× CPU cores for network I/O) to avoid saturating
//! the CPU on a background operation. Directory trees are walked iteratively
//! (no recursion) then copied in a single parallel pass.
//!
//! Callers that want low-priority I/O (e.g. `step_copy_ignored`) should call
//! [`crate::priority::lower_current_process`] before starting work.
//!
//! Every successful leaf copy calls `progress.record(..)` on the caller's
//! [`Progress`], which both feeds the TTY spinner (when enabled) and
//! accumulates the `(files, bytes)` totals the caller reads back via
//! [`Progress::totals`]. Non-interactive callers pass [`Progress::disabled`]
//! to skip the spinner; counting still happens.
//!
//! Each record carries a [`DataCopy`] saying whether the filesystem shared the
//! source's extents or wrote the bytes out, so a caller can report what the
//! copy actually cost on disk. `reflink_or_copy` returns that for free: `None`
//! when the platform's clone syscall succeeded, `Some(bytes)` when it fell
//! through to `fs::copy`. The signal is exact per file but says only that a
//! clone did not happen, never why — an unsupported filesystem and a
//! cross-device copy are indistinguishable here.
//!
//! A copied regular file gets its source's modification time, as `cp -a` and
//! `cp -p` give it, on every platform. APFS clones and Windows' `CopyFileEx`
//! carry it over already; Linux's `FICLONE` and the byte-copy fallback write the
//! time of the copy, and since leaves copy in parallel, that time orders files by
//! thread scheduling. Build tools compare these times. Cargo marks a crate dirty
//! when a dependency's output is newer than its own (#4248), and treats an output
//! newer than its sources as up to date. Source times keep both comparisons as
//! they were in the source tree, and they leave copied outputs older than sources
//! that `git worktree add` just checked out, so those rebuild rather than reuse
//! an artifact built from other sources. Symlinks and directories copied one by
//! one keep the time of the copy.

use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Context;
use rayon::prelude::*;

use crate::path::{canonicalize_with_parents, format_path_for_display};
use crate::progress::{DataCopy, Progress};

/// Whether a copy may fall back to writing bytes when reflink is unavailable.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum CopyMode {
    /// Reflink when supported, falling back to a full byte copy otherwise.
    #[default]
    Auto,
    /// Require copy-on-write reflinks; never fall back to a byte copy.
    ReflinkOnly,
}

/// Pins the reflink behavior for tests across APFS, ext4, and NTFS:
/// `1` treats copies as reflinked, `0` as full byte copies.
///
/// Whether a clone succeeds is a property of the filesystem under the test's
/// temp directory, and CI spans APFS, ext4, and NTFS — so without this seam no
/// single snapshot could hold on all three, and the branch a given run took
/// would be invisible. Under [`CopyMode::Auto`] it overrides only the reported
/// label (the copy still attempts a reflink). Under [`CopyMode::ReflinkOnly`]
/// and [`supports_reflink`], it also pins reflink availability so tests can
/// exercise both the supported and skipped paths on every platform.
static FORCED_DATA_COPY: LazyLock<Option<DataCopy>> =
    LazyLock::new(
        || match std::env::var("WORKTRUNK_TEST_REFLINK").as_deref() {
            Ok("1") => Some(DataCopy::Reflinked),
            Ok("0") => Some(DataCopy::Written),
            _ => None,
        },
    );

/// Read `reflink_or_copy`'s success value, which reports the *fallback*: `None`
/// is the platform's clone syscall having succeeded, `Some(bytes)` the byte copy
/// that stood in for it.
///
/// A named function rather than an inline `if`, because no filesystem exercises
/// both arms — a run on APFS never sees the fallback, one on ext4 never sees the
/// clone — so the mapping is pinned by a unit test rather than by whichever
/// runner happens to execute it.
fn classify_copy(fallback: Option<u64>) -> DataCopy {
    match fallback {
        None => DataCopy::Reflinked,
        Some(_) => DataCopy::Written,
    }
}

/// Whether an I/O error from `reflink_copy::reflink` means copy-on-write
/// cloning is unavailable between these paths (unsupported filesystem,
/// cross-device mount, btrfs `nodatacow`, or container-blocked `FICLONE`), as
/// opposed to an operational error like an unwritable destination (`EACCES`).
fn is_reflink_unsupported(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        ErrorKind::Unsupported | ErrorKind::CrossesDevices | ErrorKind::InvalidInput
    ) {
        return true;
    }
    // Some filesystems and sandboxes answer FICLONE with EPERM or ENOTTY
    // rather than EOPNOTSUPP (#4433). Keep EACCES (unwritable destination)
    // an error.
    #[cfg(unix)]
    if matches!(
        err.raw_os_error(),
        Some(code)
            if code == rustix::io::Errno::PERM.raw_os_error()
                || code == rustix::io::Errno::NOTTY.raw_os_error()
    ) {
        return true;
    }
    // On Windows, NTFS and FAT32 answer FSCTL_GET_INTEGRITY_INFORMATION and
    // FSCTL_DUPLICATE_EXTENTS_TO_FILE with ERROR_INVALID_FUNCTION (1), which
    // std maps to ErrorKind::Uncategorized rather than Unsupported.
    #[cfg(windows)]
    if err.raw_os_error() == Some(1) {
        return true;
    }
    false
}

/// The decision half of [`probe_reflink`], split out so unit tests pin every
/// error classification independently of the host filesystem.
fn classify_reflink_probe<T>(result: io::Result<T>) -> io::Result<bool> {
    match result {
        Ok(_) => Ok(true),
        Err(e) if is_reflink_unsupported(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Probe whether `src_dir` and `dest_dir` support copy-on-write reflinks by
/// attempting to clone a 1-byte temporary file across them.
///
/// A 1-byte file (rather than empty) ensures the kernel exercises real extent
/// sharing instead of a zero-extent no-op. Both temporary files are removed
/// before returning.
fn probe_reflink_io(src_dir: &Path, dest_dir: &Path) -> io::Result<bool> {
    let mut src_tmp = tempfile::Builder::new()
        .prefix(".wt-reflink-probe.")
        .suffix(".tmp")
        .tempfile_in(src_dir)?;
    src_tmp.write_all(b"x")?;
    // Close the write handle before cloning so Windows/NFS don't see a live writer.
    let src_probe = src_tmp.into_temp_path();

    let result = tempfile::Builder::new()
        .prefix(".wt-reflink-probe.")
        .suffix(".dst.tmp")
        .make_in(dest_dir, |dest_probe| {
            reflink_copy::reflink(&src_probe, dest_probe)
        });
    classify_reflink_probe(result)
}

fn probe_reflink(src_dir: &Path, dest_dir: &Path) -> anyhow::Result<bool> {
    probe_reflink_io(src_dir, dest_dir).with_context(|| {
        format!(
            "probing reflink support from {} to {}",
            format_path_for_display(src_dir),
            format_path_for_display(dest_dir)
        )
    })
}

/// Linux filesystem types that never support `ioctl(FICLONE)`.
///
/// Other filesystems (btrfs, XFS, bcachefs, NFSv4.2, overlayfs, FUSE, ...) may
/// or may not support cloning depending on mount or mkfs options, so they stay
/// undecided here and fall through to the write probe on live runs.
#[cfg(target_os = "linux")]
fn linux_fs_lacks_reflink(fs_type: rustix::fs::FsWord) -> bool {
    const EXT_SUPER_MAGIC: rustix::fs::FsWord = 0xEF53; // ext2/ext3/ext4
    const TMPFS_MAGIC: rustix::fs::FsWord = 0x0102_1994;
    matches!(fs_type, EXT_SUPER_MAGIC | TMPFS_MAGIC)
}

/// Check whether copy-on-write reflinks are supported between `src_dir` and
/// `dest_dir` without creating or modifying any files.
///
/// Returns `Some(true)` or `Some(false)` when a read-only check decides
/// support (the `WORKTRUNK_TEST_REFLINK` test override, Windows volume flags,
/// Linux filesystems known never to support `FICLONE`, or macOS cross-device
/// mounts), and `None` when only an actual clone attempt can tell.
pub fn check_reflink_support_readonly(src_dir: &Path, dest_dir: &Path) -> Option<bool> {
    if let Some(forced) = *FORCED_DATA_COPY {
        return Some(matches!(forced, DataCopy::Reflinked));
    }
    #[cfg(windows)]
    match reflink_copy::check_reflink_support(src_dir, dest_dir) {
        Ok(reflink_copy::ReflinkSupport::Supported) => return Some(true),
        Ok(reflink_copy::ReflinkSupport::NotSupported) => return Some(false),
        Ok(reflink_copy::ReflinkSupport::Unknown) | Err(_) => {}
    }
    #[cfg(target_os = "linux")]
    if let (Ok(src_fs), Ok(dest_fs)) = (rustix::fs::statfs(src_dir), rustix::fs::statfs(dest_dir))
        && (linux_fs_lacks_reflink(src_fs.f_type) || linux_fs_lacks_reflink(dest_fs.f_type))
    {
        return Some(false);
    }
    #[cfg(target_os = "macos")]
    if let (Ok(src_meta), Ok(dest_meta)) = (fs::metadata(src_dir), fs::metadata(dest_dir)) {
        use std::os::unix::fs::MetadataExt;
        if src_meta.dev() != dest_meta.dev() {
            return Some(false);
        }
    }
    None
}

/// Check whether copy-on-write reflinks are supported between `src_dir` and
/// `dest_dir` (same reflink-capable filesystem, e.g. APFS, btrfs, XFS, ReFS).
pub fn supports_reflink(src_dir: &Path, dest_dir: &Path) -> anyhow::Result<bool> {
    match check_reflink_support_readonly(src_dir, dest_dir) {
        Some(supported) => Ok(supported),
        None => probe_reflink(src_dir, dest_dir),
    }
}

/// `reflink_copy::reflink_or_copy`, also falling back to a byte copy when the
/// clone is rejected with `PermissionDenied`.
///
/// The crate passes `PermissionDenied` straight through, but some filesystems
/// answer `FICLONE` with `EPERM` rather than `EOPNOTSUPP` (#4433), where
/// `cp --reflink=auto` copies the file anyway. A genuine permission problem on
/// the source or destination fails the retry with the same error. The crate
/// removes a destination it created before returning the error, so the retry
/// goes through [`copy_to_new_file`] rather than `fs::copy`, which would
/// overwrite a file another process put there in between.
fn reflink_or_copy(src: &Path, dest: &Path) -> io::Result<Option<u64>> {
    fall_back_on_rejected_reflink(reflink_copy::reflink_or_copy(src, dest), || {
        copy_to_new_file(src, dest)
    })
}

/// The parent directory of `path`, substituting `.` for a bare filename whose
/// `Path::parent` is `Some("")` (which no directory call accepts).
fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Byte-copy `src` to `dest` without ever replacing something already there,
/// failing with `AlreadyExists` if `dest` is occupied, and give it the source's
/// permissions.
///
/// The bytes go to a temp file beside `dest`, which is then persisted with a
/// no-clobber rename, so `dest` only ever appears complete. A failed copy
/// cleans up only that temp file — never `dest`, which another process may
/// have created meanwhile — and a cleanup that fails is reported rather than
/// leaving a stray file behind silently.
fn copy_to_new_file(src: &Path, dest: &Path) -> io::Result<u64> {
    let mut reader = fs::File::open(src)?;
    let permissions = reader.metadata()?.permissions();
    let mut temp = tempfile::Builder::new()
        .prefix(".wt-tmp.")
        .suffix(".tmp")
        .tempfile_in(parent_dir(dest))?;
    let copied = io::copy(&mut reader, &mut temp)
        .and_then(|bytes| temp.as_file().set_permissions(permissions).map(|()| bytes));
    match copied {
        Ok(bytes) => match temp.persist_noclobber(dest) {
            Ok(_) => Ok(bytes),
            Err(e) => Err(discard_temp(e.file, e.error)),
        },
        Err(e) => Err(discard_temp(temp, e)),
    }
}

/// Remove a temp file after `err`, returning `err` — or, if the removal itself
/// fails, an error naming the file left behind.
fn discard_temp(temp: tempfile::NamedTempFile, err: io::Error) -> io::Error {
    let path = temp.path().to_path_buf();
    match temp.close() {
        Ok(()) => err,
        Err(cleanup) => io::Error::other(format!(
            "{err}; also failed to remove temporary file {}: {cleanup}",
            path.display()
        )),
    }
}

/// The decision half of [`reflink_or_copy`], split out because no CI
/// filesystem rejects a clone with `EPERM`.
fn fall_back_on_rejected_reflink(
    result: io::Result<Option<u64>>,
    copy: impl FnOnce() -> io::Result<u64>,
) -> io::Result<Option<u64>> {
    match result {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            tracing::debug!("reflink rejected ({e}), falling back to a byte copy");
            copy().map(Some)
        }
        result => result,
    }
}

/// Capped at 4 threads to avoid saturating the CPU — the global rayon pool is
/// much larger (2× CPU cores, tuned for network I/O in `wt list`).
static COPY_POOL: LazyLock<rayon::ThreadPool> = LazyLock::new(|| {
    rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .expect("failed to build copy thread pool")
});

/// Copy a single file or symlink, using reflink (COW) when possible.
///
/// Detects symlinks via `symlink_metadata` on the source. Returns
/// `Some((bytes, data))` when the entry was copied — the source's logical byte
/// size, and whether the filesystem shared its extents — or `None` if skipped
/// because the destination already exists, or because the source vanished after
/// the caller's directory walk collected it (e.g. a concurrent build
/// deleting/replacing a build artifact). A symlink reports
/// [`DataCopy::Neither`]: its content is a path, so there are no extents either
/// to share or to write, and counting it on either side would make a tree full
/// of symlinks read as a partial reflink failure. When `force` is true,
/// existing entries are removed before copying.
///
/// The vanished-source skip never costs the destination a file: the source is
/// stat'd before `force` removes anything, so a source that is already gone
/// leaves the destination untouched. A source that disappears in the narrower
/// window between that stat and the copy is an error only when `force` had
/// already removed an existing destination — silently reporting a skip would
/// leave a hole where a file used to be. Where there was nothing to remove,
/// that window is a skip like any other.
///
/// The vanished-source skips log at debug, so `wt -vv` explains a short file
/// count; the idempotent destination-already-exists skip stays silent.
///
/// When `root` is `Some`, refuses destination paths whose parent resolves
/// outside `root`. The check guards the parent chain, not the final leaf, so
/// leaf-symlink behavior is preserved (without `force` the symlink is skipped;
/// with `force` the symlink itself is replaced).
///
/// A copied regular file gets the source's modification time (see the module
/// docs).
pub fn copy_leaf(
    src: &Path,
    dest: &Path,
    root: Option<&Path>,
    force: bool,
) -> anyhow::Result<Option<(u64, DataCopy)>> {
    copy_leaf_with_mode(src, dest, root, force, CopyMode::Auto)
}

/// Like [`copy_leaf`], honoring `mode` so [`CopyMode::ReflinkOnly`] never
/// falls back to a byte copy on a nested non-reflink mount or btrfs
/// `nodatacow` file.
///
/// Under [`CopyMode::ReflinkOnly`], regular files whose clone fails with an
/// unsupported error are skipped (`Ok(None)`) rather than aborting the batch.
/// With `force`, the clone goes to a temporary file beside `dest` and replaces
/// `dest` only after succeeding, so a skipped or failed clone leaves any
/// existing destination intact.
pub fn copy_leaf_with_mode(
    src: &Path,
    dest: &Path,
    root: Option<&Path>,
    force: bool,
    mode: CopyMode,
) -> anyhow::Result<Option<(u64, DataCopy)>> {
    if let Some(root) = root {
        ensure_path_within_root(dest.parent().unwrap_or(dest), root)?;
    }
    // Use symlink_metadata (not exists()) because exists() follows symlinks
    // and returns false for broken ones. Checked before the source is stat'd
    // so an idempotent re-run costs one syscall per already-present leaf.
    if !force && dest.symlink_metadata().is_ok() {
        return Ok(None);
    }
    // Stat the source before `force` removes the destination: the source can
    // vanish between the caller's directory walk and this copy — e.g. a
    // concurrent build rewriting `target/`. Skip rather than fail the whole
    // batch over one file that's no longer there, and skip without having
    // deleted the destination we can no longer replace.
    let src_meta = match src.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            tracing::debug!(path = %src.display(), "skipping vanished source: {}", src.display());
            return Ok(None);
        }
        Err(e) => {
            return Err(anyhow::Error::from(e).context(format!(
                "reading metadata for {}",
                format_path_for_display(src)
            )));
        }
    };

    let is_symlink = src_meta.file_type().is_symlink();
    let bytes = src_meta.len();

    // Only a destination we actually removed can be left as a hole, so that —
    // not `force` — is what the late-window arms below guard on. Under
    // `CopyMode::ReflinkOnly` for regular files, `force` clones into a temp
    // file beside `dest` and renames it into place only after success, so
    // `dest` is never deleted ahead of time.
    let dest_removed = force && (is_symlink || mode == CopyMode::Auto) && remove_if_exists(dest)?;

    let data = if is_symlink {
        let target = match fs::read_link(src) {
            Ok(target) => target,
            // The source vanished after the stat above. If `force` removed a
            // destination, it is already gone, so this has to stay loud.
            Err(e) if e.kind() == ErrorKind::NotFound && !dest_removed => {
                tracing::debug!(path = %src.display(), "skipping vanished symlink source: {}", src.display());
                return Ok(None);
            }
            Err(e) => {
                return Err(anyhow::Error::from(e)
                    .context(format!("reading symlink {}", format_path_for_display(src))));
            }
        };
        create_symlink(&target, src, dest)?;
        DataCopy::Neither
    } else if mode == CopyMode::ReflinkOnly {
        let copied = match *FORCED_DATA_COPY {
            Some(DataCopy::Reflinked) => {
                reflink_only_copy_file(src, dest, &src_meta, force, |s, d| {
                    reflink_or_copy(s, d).map(|_| ())
                })?
            }
            _ => reflink_only_copy_file(src, dest, &src_meta, force, |s, d| {
                reflink_copy::reflink(s, d)
            })?,
        };
        let Some(data) = copied else {
            return Ok(None);
        };
        data
    } else {
        match reflink_or_copy(src, dest) {
            Ok(fallback) => {
                finalize_copied_file(dest, &src_meta)?;
                FORCED_DATA_COPY.unwrap_or(classify_copy(fallback))
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                tracing::debug!(path = %dest.display(), "skipping existing destination: {}", dest.display());
                return Ok(None);
            }
            // Same window as the `read_link` arm — and broader than a vanished
            // source, since `reflink_or_copy` also reports `NotFound` when the
            // destination's parent is missing. Both callers create the parent
            // first, so that case is latent; once `force` has removed a
            // destination it errors either way.
            Err(e) if e.kind() == ErrorKind::NotFound && !dest_removed => {
                tracing::debug!(path = %src.display(), "skipping vanished source: {}", src.display());
                return Ok(None);
            }
            Err(e) => {
                return Err(anyhow::Error::from(e).context(format!(
                    "copying {} to {}",
                    format_path_for_display(src),
                    format_path_for_display(dest)
                )));
            }
        }
    };
    Ok(Some((bytes, data)))
}

/// Apply source permissions (on non-macOS Unix) and modification time to a
/// newly created destination file.
fn finalize_copied_file(path: &Path, src_meta: &fs::Metadata) -> anyhow::Result<()> {
    // Preserve file permissions (especially the execute bit) — needed on Linux,
    // skipped on macOS.
    //
    // On btrfs/XFS, reflink (FICLONE ioctl) clones data extents only — the
    // destination gets umask-based permissions, losing execute bits.
    // std::fs::copy's fallback preserves permissions via fchmod, creating an
    // asymmetry in reflink_or_copy.
    //
    // On macOS/APFS, clonefile() already preserves the source's mode bits, so
    // this chmod is redundant — skip it to save a syscall per file.
    //
    // Refs: ioctl_ficlonerange(2), LWN Articles/331808
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        fs::set_permissions(path, src_meta.permissions())
            .context("setting destination file permissions")?;
    }
    preserve_modified(path, src_meta);
    Ok(())
}

/// Copy a regular file under [`CopyMode::ReflinkOnly`].
///
/// Without `force`, clones directly into `dest` and skips on `AlreadyExists`.
/// With `force`, clones into a sibling temp file and replaces `dest` only after
/// the clone and metadata updates succeed, so a skipped or failed clone leaves
/// any existing `dest` untouched. Unsupported clone errors (e.g. a nested
/// non-reflink mount or a btrfs `nodatacow` file) skip the file (`Ok(None)`)
/// instead of aborting the batch; operational errors still return `Err`.
fn reflink_only_copy_file(
    src: &Path,
    dest: &Path,
    src_meta: &fs::Metadata,
    force: bool,
    mut clone_fn: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> anyhow::Result<Option<DataCopy>> {
    let copy_error = |e: io::Error| {
        anyhow::Error::from(e).context(format!(
            "copying {} to {}",
            format_path_for_display(src),
            format_path_for_display(dest)
        ))
    };

    let result = if force {
        tempfile::Builder::new()
            .prefix(".wt-tmp.")
            .suffix(".tmp")
            .make_in(parent_dir(dest), |tmp| clone_fn(src, tmp))
            .map(|staged| Some(staged.into_temp_path()))
    } else {
        clone_fn(src, dest).map(|()| None)
    };

    match result {
        Ok(staged) => {
            let target = staged.as_deref().unwrap_or(dest);
            finalize_copied_file(target, src_meta)?;
            if let Some(temp_path) = staged {
                temp_path.persist(dest).map_err(|e| copy_error(e.error))?;
            }
            Ok(Some(DataCopy::Reflinked))
        }
        Err(e) if !force && e.kind() == ErrorKind::AlreadyExists => {
            tracing::debug!(path = %dest.display(), "skipping existing destination: {}", dest.display());
            Ok(None)
        }
        Err(e) if is_reflink_unsupported(&e) => {
            tracing::debug!(path = %src.display(), "skipping file without reflink support: {} ({e})", src.display());
            Ok(None)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            tracing::debug!(path = %src.display(), "skipping vanished source: {}", src.display());
            Ok(None)
        }
        Err(e) => Err(copy_error(e)),
    }
}

/// Give a copied file the source's modification time, best-effort: the contents
/// are already in place, so a file we can't reopen keeps its copy-time mtime
/// rather than failing a batch that otherwise succeeded. Logged at debug, so
/// `wt -vv` shows it.
fn preserve_modified(path: &Path, src_meta: &fs::Metadata) {
    // Windows needs a handle with FILE_WRITE_ATTRIBUTES, which a read-only
    // open doesn't grant; Unix sets times on any descriptor the owner holds.
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .open(path)
    };
    #[cfg(not(windows))]
    let file = fs::File::open(path);

    let result = src_meta
        .modified()
        .and_then(|mtime| file.and_then(|file| file.set_modified(mtime)));
    if let Err(e) = result {
        tracing::debug!(path = %path.display(), "leaving copy-time mtime on {}: {e}", path.display());
    }
}

/// Fails when `path`, with its existing ancestors' symlinks resolved, lies
/// outside `root`: a symlinked directory in a destination worktree must not
/// carry a copy or move out of it.
///
/// Returns the resolved path.
pub fn ensure_path_within_root(path: &Path, root: &Path) -> anyhow::Result<PathBuf> {
    let canonical_root = canonicalize_with_parents(root);
    let canonical_path = canonicalize_with_parents(path);

    anyhow::ensure!(
        canonical_path.starts_with(&canonical_root),
        "refusing to write outside destination worktree: {} resolves outside {}",
        format_path_for_display(path),
        format_path_for_display(root)
    );

    Ok(canonical_path)
}

/// A leaf item (file or symlink) collected during the directory walk.
struct CopyLeaf {
    src: PathBuf,
    dest: PathBuf,
}

/// Clone the directory `src` to `dest` with one `clonefile(2)` call, recording
/// each file it holds on `progress`. Returns whether it did.
///
/// The kernel clones a tree several times faster than one call per file, and
/// creates all of it or nothing. Any refusal leaves the caller to copy this
/// directory's entries itself, which tries again on each subdirectory: `dest`
/// exists, a build removed a file mid-clone, or the filesystem can't clone.
///
/// `clonefile(2)` discourages cloning directories, and an earlier version that
/// did so stalled shells while a large `target/` copied (#640). Measured again
/// on macOS 26.5 with 230,000 entries, writes and shell startups beside the
/// clone took as long as they do beside a per-file copy.
#[cfg(target_os = "macos")]
fn clone_dir(src: &Path, dest: &Path, progress: &Progress) -> bool {
    if *FORCED_DATA_COPY == Some(DataCopy::Written) || reflink_copy::reflink(src, dest).is_err() {
        return false;
    }
    COPY_POOL.install(|| record_cloned(dest, progress));
    true
}

/// Record every file under a directory [`clone_dir`] made, and remove the
/// sockets and FIFOs a clone brings along, which a copy leaves out.
///
/// The clone is complete by now, so an entry that can't be read, such as one a
/// build in the destination has already replaced, only goes uncounted.
#[cfg(target_os = "macos")]
fn record_cloned(dir: &Path, progress: &Progress) {
    let Ok(entries) =
        retry_interrupted(|| fs::read_dir(dir)?.collect::<Result<Vec<fs::DirEntry>, _>>())
    else {
        return;
    };
    entries
        .into_par_iter()
        .for_each(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => record_cloned(&entry.path(), progress),
            Ok(meta) if meta.is_file() || meta.is_symlink() => {
                progress.record(meta.len(), DataCopy::Reflinked);
            }
            Ok(_) => _ = fs::remove_file(entry.path()),
            Err(_) => {}
        });
}

/// Copy a directory tree using reflink (COW), whole directories at a time where
/// `clone_dir` can and per file elsewhere.
///
/// Walks the tree iteratively (no recursion), then copies all files and
/// symlinks in parallel on a dedicated 4-thread pool. Non-regular files
/// (sockets, FIFOs) are skipped. Existing entries at the destination
/// are skipped for idempotent usage.
///
/// When `force` is true, existing files and symlinks at the destination are
/// removed before copying.
///
/// Sources that disappear mid-walk — a concurrent build rewriting the tree —
/// are skipped rather than failing the batch: a subdirectory that vanishes
/// before it is read is dropped along with its contents, an entry that vanishes
/// between listing and `file_type` is dropped, and a directory that vanishes
/// after its contents copy keeps the destination's default permissions instead
/// of the source's. Every such skip logs at debug (`wt -vv`). The tree's own
/// root is the exception: the caller named it, so its absence is an error.
///
/// Returns how many of the entries the walk collected to copy were not copied.
/// A pure copy ignores it; a caller that deletes the source afterwards must
/// refuse on a non-zero count, since the source still holds content the
/// destination never received. A non-regular file is dropped at classification
/// rather than counted: it carries no content the destination can be short of,
/// so refusing over one would cost a caller the whole operation to protect
/// nothing. Zero does not prove the destination holds everything the source
/// does — a file created after `read_dir` snapshots its directory is never seen,
/// and copy-then-delete cannot close that without a rename.
///
/// Each copied leaf is recorded on `progress` —
/// skipped entries are not counted — so a `progress` dedicated to this call
/// reports `(files_copied, bytes_copied)` in `totals()` afterwards; a shared
/// one accumulates across calls.
///
/// When `root` is `Some`, refuses destination directory ancestry that resolves
/// outside `root`. Leaves inherit the guarantee because `entry.file_name()` is
/// a single basename and cannot escape the validated parent directory.
#[must_use = "a caller that deletes the source must refuse on a non-zero skip count"]
pub fn copy_dir_recursive(
    src: &Path,
    dest: &Path,
    root: Option<&Path>,
    force: bool,
    progress: &Progress,
) -> anyhow::Result<usize> {
    copy_dir_recursive_with_mode(src, dest, root, force, CopyMode::Auto, &|_| false, progress)
}

/// Like [`copy_dir_recursive`], honoring `mode` for every regular file leaf.
///
/// `preserve` names destination paths below `dest` (under their resolved
/// directory when `root` is given) that `force` must not overwrite. A matched
/// path behaves as `force = false` — existing entries (files, symlinks, or
/// tracked paths under a source directory) are left untouched while missing
/// files are still written.
#[must_use = "a caller that deletes the source must refuse on a non-zero skip count"]
pub fn copy_dir_recursive_with_mode(
    src: &Path,
    dest: &Path,
    root: Option<&Path>,
    force: bool,
    mode: CopyMode,
    preserve: &(dyn Fn(&Path) -> bool + Sync),
    progress: &Progress,
) -> anyhow::Result<usize> {
    // Phase 1: Walk directories iteratively, creating dest dirs and collecting leaves.
    let mut skipped = 0usize;
    let mut leaves = Vec::new();
    // The bool marks the tree's own root: the caller named it, so its absence
    // is a real error, while a subdirectory that disappears mid-walk is the
    // same concurrent-build race `copy_leaf` skips over.
    let mut dir_stack = vec![(src.to_path_buf(), dest.to_path_buf(), true)];
    #[cfg(unix)]
    let mut dirs_for_perms: Vec<(PathBuf, PathBuf)> = Vec::new();

    while let Some((src_dir, dest_dir, is_root)) = dir_stack.pop() {
        let dest_dir = match root {
            Some(root) => ensure_path_within_root(&dest_dir, root)?,
            None => dest_dir,
        };

        #[cfg(target_os = "macos")]
        if clone_dir(&src_dir, &dest_dir, progress) {
            continue;
        }

        // Read the source before creating the destination directory, so a
        // subtree that vanished leaves no empty directory behind.
        let entries = match retry_interrupted(|| {
            fs::read_dir(&src_dir).and_then(|it| it.collect::<Result<Vec<_>, _>>())
        }) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound && !is_root => {
                tracing::debug!(path = %src_dir.display(), "skipping vanished directory: {}", src_dir.display());
                skipped += 1;
                continue;
            }
            Err(e) => {
                return Err(anyhow::Error::from(e).context(format!(
                    "reading directory {}",
                    format_path_for_display(&src_dir)
                )));
            }
        };

        fs::create_dir_all(&dest_dir).with_context(|| {
            format!("creating directory {}", format_path_for_display(&dest_dir))
        })?;
        #[cfg(unix)]
        dirs_for_perms.push((src_dir.clone(), dest_dir.clone()));

        for entry in entries {
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                // The entry was listed but is gone already — same race.
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    tracing::debug!(path = %entry.path().display(), "skipping vanished entry: {}", entry.path().display());
                    skipped += 1;
                    continue;
                }
                Err(e) => {
                    return Err(anyhow::Error::from(e).context(format!(
                        "reading metadata for {}",
                        format_path_for_display(&entry.path())
                    )));
                }
            };
            let src_path = entry.path();
            let dest_path = dest_dir.join(entry.file_name());

            if file_type.is_dir() {
                if force && preserve(&dest_path) && dest_path.symlink_metadata().is_ok() {
                    skipped += 1;
                    continue;
                }
                dir_stack.push((src_path, dest_path, false));
            } else if file_type.is_file() || file_type.is_symlink() {
                leaves.push(CopyLeaf {
                    src: src_path,
                    dest: dest_path,
                });
            } else {
                tracing::debug!(path = %src_path.display(), "skipping non-regular file: {}", src_path.display());
            }
        }
    }

    // Phase 2: Copy all leaves in parallel.
    let skipped_leaves = AtomicUsize::new(0);
    COPY_POOL.install(|| {
        leaves
            .par_iter()
            .try_for_each(|leaf| -> anyhow::Result<()> {
                let leaf_force = force && !preserve(&leaf.dest);
                match copy_leaf_with_mode(&leaf.src, &leaf.dest, None, leaf_force, mode)? {
                    Some((bytes, data)) => progress.record(bytes, data),
                    None => {
                        skipped_leaves.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok(())
            })
    })?;
    skipped += skipped_leaves.into_inner();

    // Phase 3: Preserve source directory permissions AFTER copying contents.
    // Must be done after copying — if the source lacks write permission (e.g., 0o555),
    // setting it before copying would make the destination read-only and fail the copies.
    #[cfg(unix)]
    for (src_dir, dest_dir) in &dirs_for_perms {
        let src_perms = match fs::metadata(src_dir) {
            Ok(meta) => meta.permissions(),
            // The source directory went away after its contents were copied.
            // The destination is already written; leave it with the default
            // permissions rather than failing a batch that otherwise succeeded.
            Err(e) if e.kind() == ErrorKind::NotFound => {
                tracing::debug!(path = %src_dir.display(), "skipping permissions for vanished directory: {}", src_dir.display());
                skipped += 1;
                continue;
            }
            Err(e) => {
                return Err(anyhow::Error::from(e).context(format!(
                    "reading permissions for {}",
                    format_path_for_display(src_dir)
                )));
            }
        };
        fs::set_permissions(dest_dir, src_perms).with_context(|| {
            format!(
                "setting permissions on {}",
                format_path_for_display(dest_dir)
            )
        })?;
    }

    Ok(skipped)
}

/// Remove a file, ignoring "not found" errors. Reports whether one was removed,
/// which is what tells `copy_leaf` whether a later skip would leave a hole.
fn remove_if_exists(path: &Path) -> anyhow::Result<bool> {
    if let Err(e) = fs::remove_file(path) {
        anyhow::ensure!(e.kind() == ErrorKind::NotFound, e);
        return Ok(false);
    }
    Ok(true)
}

/// Create a symlink, handling platform differences.
fn create_symlink(target: &Path, src_path: &Path, dest_path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let _ = src_path; // Used on Windows to determine symlink type
        std::os::unix::fs::symlink(target, dest_path)
            .with_context(|| format!("creating symlink {}", format_path_for_display(dest_path)))?;
    }
    #[cfg(windows)]
    {
        let is_dir = src_path.metadata().map(|m| m.is_dir()).unwrap_or(false);
        if is_dir {
            std::os::windows::fs::symlink_dir(target, dest_path).with_context(|| {
                format!("creating symlink {}", format_path_for_display(dest_path))
            })?;
        } else {
            std::os::windows::fs::symlink_file(target, dest_path).with_context(|| {
                format!("creating symlink {}", format_path_for_display(dest_path))
            })?;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, src_path, dest_path);
        anyhow::bail!("symlink creation not supported on this platform");
    }
    Ok(())
}

/// Runs `op` again while it fails with `EINTR`, as std's own read and write
/// loops do.
///
/// A directory read on macOS has failed with `EINTR` while several
/// background copies ran at once (#5185); reading the directory again from
/// the start is safe. A signal that cancels the command stops the retries, so
/// Ctrl-C still ends the copy.
pub(crate) fn retry_interrupted<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match op() {
            Err(e) if e.kind() == ErrorKind::Interrupted => {
                #[cfg(unix)]
                if crate::signal_forwarder::operation_interrupt_signal().is_some() {
                    return Err(e);
                }
                tracing::debug!("retrying interrupted read: {e}");
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_retry_interrupted_retries_eintr_only() {
        let mut calls = 0;
        let result = retry_interrupted(|| {
            calls += 1;
            if calls < 3 {
                Err(io::Error::from(ErrorKind::Interrupted))
            } else {
                Ok(calls)
            }
        });
        assert_eq!(result.unwrap(), 3);

        let mut calls = 0;
        let result: io::Result<()> = retry_interrupted(|| {
            calls += 1;
            Err(io::Error::from(ErrorKind::PermissionDenied))
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::PermissionDenied);
        assert_eq!(calls, 1);
    }

    #[test]
    fn test_remove_if_exists_nonexistent() {
        // NotFound is silently ignored, and reported as "nothing removed"
        assert!(!remove_if_exists(Path::new("/nonexistent/file")).unwrap());
    }

    #[test]
    fn test_remove_if_exists_reports_removal() {
        let dir = crate::testing::tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, b"contents").unwrap();

        assert!(remove_if_exists(&file).unwrap());
        assert!(!file.exists());
    }

    #[test]
    fn test_remove_if_exists_not_a_file() {
        // Trying to remove a directory with remove_file produces a non-NotFound error
        let dir = std::env::temp_dir();
        assert!(remove_if_exists(&dir).is_err());
    }

    #[test]
    fn test_copy_leaf_skips_vanished_source() {
        // Simulates a source file that existed during the caller's directory
        // walk but is gone by copy time (e.g. a concurrent build rewriting
        // `target/`). Should be skipped, not treated as a fatal error.
        let dest_dir = crate::testing::tempdir().unwrap();
        let src = dest_dir.path().join("does-not-exist");
        let dest = dest_dir.path().join("dest");

        let result = copy_leaf(&src, &dest, None, false).unwrap();

        assert_eq!(result, None);
        assert!(!dest.exists());
    }

    #[test]
    fn test_copy_leaf_force_keeps_destination_when_source_vanished() {
        // Under `force` the skip must not cost the destination its contents:
        // the source is stat'd before the destination is removed, so a source
        // that is already gone leaves the existing destination in place.
        let dir = crate::testing::tempdir().unwrap();
        let src = dir.path().join("does-not-exist");
        let dest = dir.path().join("dest");
        fs::write(&dest, b"pre-existing content").unwrap();

        let result = copy_leaf(&src, &dest, None, true).unwrap();

        assert_eq!(result, None);
        assert_eq!(fs::read(&dest).unwrap(), b"pre-existing content");
    }

    #[test]
    fn test_copy_leaf_skips_existing_destination() {
        // The destination check moved ahead of the source stat; without
        // `force` an existing destination still wins and keeps its contents.
        let dir = crate::testing::tempdir().unwrap();
        let src = dir.path().join("src");
        let dest = dir.path().join("dest");
        fs::write(&src, b"source content").unwrap();
        fs::write(&dest, b"pre-existing content").unwrap();

        let result = copy_leaf(&src, &dest, None, false).unwrap();

        assert_eq!(result, None);
        assert_eq!(fs::read(&dest).unwrap(), b"pre-existing content");
    }

    #[test]
    fn test_classify_copy_reads_the_fallback() {
        // `reflink_or_copy` reports what it fell back to, so the absent value
        // is the successful clone. Asserted here because a filesystem only ever
        // produces one of the two.
        assert_eq!(classify_copy(None), DataCopy::Reflinked);
        assert_eq!(classify_copy(Some(4096)), DataCopy::Written);
    }

    #[test]
    fn test_reflink_rejected_with_eperm_falls_back_to_copy() {
        // Some filesystems reject FICLONE with EPERM rather than EOPNOTSUPP
        // (#4433); `reflink_or_copy` returns that without trying `fs::copy`.
        let rejected = Err(io::Error::from(ErrorKind::PermissionDenied));
        let result = fall_back_on_rejected_reflink(rejected, || Ok(42));
        assert_eq!(result.unwrap(), Some(42));

        // A real permission problem fails the retry too, and is reported.
        let rejected = Err(io::Error::from(ErrorKind::PermissionDenied));
        let result = fall_back_on_rejected_reflink(rejected, || {
            Err(io::Error::from(ErrorKind::PermissionDenied))
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::PermissionDenied);

        // Other outcomes pass through without a retry.
        let retry = || -> io::Result<u64> { panic!("retried") };
        assert_eq!(
            fall_back_on_rejected_reflink(Ok(None), retry).unwrap(),
            None
        );
        let exists = Err(io::Error::from(ErrorKind::AlreadyExists));
        assert_eq!(
            fall_back_on_rejected_reflink(exists, retry)
                .unwrap_err()
                .kind(),
            ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn test_rejected_reflink_fallback_does_not_overwrite_racing_destination() {
        // The crate removes the destination it created before returning
        // `PermissionDenied`; a file another process puts there before the
        // byte copy must survive, and the `AlreadyExists` it causes is what
        // `copy_leaf` skips on.
        let temp = crate::testing::tempdir().unwrap();
        let src = temp.path().join("src");
        let dest = temp.path().join("dest");
        fs::write(&src, "source").unwrap();

        let rejected = Err(io::Error::from(ErrorKind::PermissionDenied));
        let result = fall_back_on_rejected_reflink(rejected, || {
            fs::write(&dest, "racer").unwrap();
            copy_to_new_file(&src, &dest)
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&dest).unwrap(), "racer");
        // The no-clobber persist removed its temp file.
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
    }

    #[test]
    fn test_copy_to_new_file_copies_contents_and_mode() {
        let temp = crate::testing::tempdir().unwrap();
        let src = temp.path().join("script.sh");
        let dest = temp.path().join("copy.sh");
        fs::write(&src, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&src, fs::Permissions::from_mode(0o751)).unwrap();
        }

        assert_eq!(copy_to_new_file(&src, &dest).unwrap(), 10);
        assert_eq!(fs::read_to_string(&dest).unwrap(), "#!/bin/sh\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&dest).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o751);
        }

        // A missing source creates nothing.
        let missing = temp.path().join("missing");
        let dest = temp.path().join("never");
        assert_eq!(
            copy_to_new_file(&missing, &dest).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert!(dest.symlink_metadata().is_err());

        // A copy that fails partway leaves nothing at the destination and no
        // temp file. On Unix a directory opens as a file, so the read is what
        // fails.
        #[cfg(unix)]
        {
            let src_dir = temp.path().join("dir");
            fs::create_dir(&src_dir).unwrap();
            let out = crate::testing::tempdir().unwrap();
            let dest = out.path().join("partial");
            assert!(copy_to_new_file(&src_dir, &dest).is_err());
            assert_eq!(fs::read_dir(out.path()).unwrap().count(), 0);
        }
    }

    /// Cleanup after a failed copy only touches the temp file it created, so a
    /// file another process puts at the destination during the copy survives.
    #[cfg(unix)]
    #[test]
    fn test_failed_copy_cleanup_leaves_racing_destination() {
        let temp = crate::testing::tempdir().unwrap();
        let out = crate::testing::tempdir().unwrap();
        let dest = out.path().join("dest");
        fs::write(&dest, "racer").unwrap();

        assert!(copy_to_new_file(temp.path(), &dest).is_err());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "racer");
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 1);
    }

    #[test]
    fn test_discard_temp_reports_cleanup_failure() {
        let dir = crate::testing::tempdir().unwrap();

        let temp = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        let err = discard_temp(temp, io::Error::from(ErrorKind::AlreadyExists));
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

        // The temp file is already gone, so removing it fails. Unix only:
        // Windows can't reliably delete a file another handle holds open.
        #[cfg(unix)]
        {
            let temp = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            fs::remove_file(temp.path()).unwrap();
            let err = discard_temp(temp, io::Error::from(ErrorKind::AlreadyExists));
            assert!(
                err.to_string()
                    .contains("also failed to remove temporary file"),
                "{err}"
            );
        }
    }

    #[test]
    fn test_copy_leaf_force_replaces_existing_destination() {
        // The counterpart: with `force` the destination is removed and the
        // source copied over it, reporting the source's byte count.
        let dir = crate::testing::tempdir().unwrap();
        let src = dir.path().join("src");
        let dest = dir.path().join("dest");
        fs::write(&src, b"source content").unwrap();
        fs::write(&dest, b"pre-existing content").unwrap();

        let result = copy_leaf(&src, &dest, None, true).unwrap();

        // Only the byte half is asserted: whether the copy reflinked depends on
        // the filesystem under the temp dir, which varies across CI runners.
        assert_eq!(
            result.map(|(bytes, _)| bytes),
            Some(b"source content".len() as u64)
        );
        assert_eq!(fs::read(&dest).unwrap(), b"source content");
    }

    #[test]
    fn test_copy_dir_recursive_counts_skipped_existing_destination() {
        // The skipped count is what tells a caller that deletes the source
        // whether the destination received everything. An idempotent re-run
        // skips a leaf that is already there, and says so.
        let dir = crate::testing::tempdir().unwrap();
        let src = dir.path().join("src");
        let dest = dir.path().join("dest");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(src.join("a"), b"a").unwrap();
        fs::write(src.join("b"), b"b").unwrap();
        fs::write(dest.join("a"), b"pre-existing").unwrap();

        let skipped = copy_dir_recursive(&src, &dest, None, false, &Progress::disabled()).unwrap();

        assert_eq!(skipped, 1);
        assert_eq!(fs::read(dest.join("a")).unwrap(), b"pre-existing");
        assert_eq!(fs::read(dest.join("b")).unwrap(), b"b");
    }

    #[cfg(unix)]
    #[test]
    fn test_copy_dir_recursive_does_not_count_a_non_regular_file() {
        // A socket is dropped at classification, not counted: the count exists
        // so a caller that deletes the source can refuse, and a socket carries
        // no content that refusal would protect.
        let dir = crate::testing::tempdir().unwrap();
        let src = dir.path().join("src");
        let dest = dir.path().join("dest");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("regular"), b"content").unwrap();
        let listener = std::os::unix::net::UnixListener::bind(src.join("sock")).unwrap();
        drop(listener);
        // Closing the fd doesn't unlink, so the socket is still there to
        // classify. Asserted, so a zero count can't come from an empty fixture.
        assert!(src.join("sock").exists());

        let skipped = copy_dir_recursive(&src, &dest, None, true, &Progress::disabled()).unwrap();

        assert_eq!(skipped, 0);
        assert_eq!(fs::read(dest.join("regular")).unwrap(), b"content");
        assert!(!dest.join("sock").exists());
    }

    #[test]
    fn test_copy_dir_recursive_reports_no_skips_for_a_complete_copy() {
        // The control: a clean copy reports zero, which is what lets a move
        // treat any non-zero count as a reason to keep the source.
        let dir = crate::testing::tempdir().unwrap();
        let src = dir.path().join("src");
        let dest = dir.path().join("dest");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("a"), b"a").unwrap();
        fs::write(src.join("nested").join("b"), b"b").unwrap();

        let skipped = copy_dir_recursive(&src, &dest, None, true, &Progress::disabled()).unwrap();

        assert_eq!(skipped, 0);
        assert_eq!(fs::read(dest.join("nested").join("b")).unwrap(), b"b");
    }

    #[test]
    fn test_copy_dir_recursive_copies_a_tree_deeper_than_windows_max_path() {
        // A `node_modules` tree nests deep enough to push the destination past
        // Windows' 260-character path limit. The containment check canonicalizes
        // both ends, and used to get one spelling for the long destination and
        // another for its short root — so the copy was refused as "outside" a
        // worktree it was inside (#3898). Off Windows the depth is unremarkable
        // and this just exercises a deep tree.
        let dir = crate::testing::tempdir().unwrap();
        let src_root = dir.path().join("src");
        let dest_root = dir.path().join("dest");

        let mut relative = PathBuf::from("node_modules");
        while dest_root.join(&relative).as_os_str().len() < 320 {
            relative.push("nested-dependency-directory");
        }
        let deep_src = src_root.join(&relative);
        fs::create_dir_all(&deep_src).unwrap();
        // The real destination root is an existing worktree.
        fs::create_dir_all(&dest_root).unwrap();
        fs::write(deep_src.join("payload.txt"), b"deep file").unwrap();

        let skipped = copy_dir_recursive(
            &src_root.join("node_modules"),
            &dest_root.join("node_modules"),
            Some(&dest_root),
            false,
            &Progress::disabled(),
        )
        .expect("a tree inside the destination root should copy");

        assert_eq!(skipped, 0);
        assert_eq!(
            fs::read(dest_root.join(&relative).join("payload.txt")).unwrap(),
            b"deep file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_copy_leaf_preserves_mtime_of_a_read_only_file() {
        // A read-only source copies to a read-only destination; setting its
        // time must not need write access to it.
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::testing::tempdir().unwrap();
        let src = dir.path().join("src");
        let dest = dir.path().join("dest");
        fs::write(&src, b"content").unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
        fs::File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(old)
            .unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o444)).unwrap();

        copy_leaf(&src, &dest, None, false).unwrap();

        let meta = fs::metadata(&dest).unwrap();
        assert_eq!(meta.modified().unwrap(), old);
        assert_eq!(meta.permissions().mode() & 0o777, 0o444);
    }

    #[test]
    fn test_copy_dir_recursive_missing_source_root_errors() {
        // A subdirectory that vanishes mid-walk is skipped, but the root the
        // caller named is not — its absence is a real error, and nothing is
        // created at the destination.
        let dir = crate::testing::tempdir().unwrap();
        let src = dir.path().join("does-not-exist");
        let dest = dir.path().join("dest");

        let err = copy_dir_recursive(&src, &dest, None, false, &Progress::disabled()).unwrap_err();

        assert!(
            err.to_string().contains("reading directory"),
            "error should name the failing operation and path, got: {err:#}"
        );
        assert!(!dest.exists());
    }

    /// Failed filesystem operations retain their cause and quote paths that
    /// contain spaces, including failures before any data can be copied.
    #[cfg(unix)]
    #[test]
    fn test_copy_errors_quote_paths_and_retain_io_causes() {
        let dir = crate::testing::test_tempdir();
        let blocker = dir.path().join("file as parent");
        fs::write(&blocker, b"existing data").unwrap();
        let invalid_source = blocker.join("child");
        let dest = dir.path().join("destination");
        let metadata_error = copy_leaf(&invalid_source, &dest, None, false).unwrap_err();
        assert!(metadata_error.downcast_ref::<std::io::Error>().is_some());
        assert_eq!(
            metadata_error.to_string(),
            format!("reading metadata for '{}'", invalid_source.display())
        );
        assert!(!dest.exists());

        let src = dir.path().join("source");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("data"), b"data").unwrap();
        let invalid_dest = blocker.join("destination");
        let directory_error =
            copy_dir_recursive(&src, &invalid_dest, None, false, &Progress::disabled())
                .unwrap_err();
        assert!(directory_error.downcast_ref::<std::io::Error>().is_some());
        assert_eq!(
            directory_error.to_string(),
            format!("creating directory '{}'", invalid_dest.display())
        );

        let source_file = src.join("source file");
        fs::write(&source_file, b"source data").unwrap();
        let copy_error = copy_leaf(&source_file, &invalid_dest, None, false).unwrap_err();
        assert!(copy_error.downcast_ref::<std::io::Error>().is_some());
        assert_eq!(
            copy_error.to_string(),
            format!(
                "copying '{}' to '{}'",
                source_file.display(),
                invalid_dest.display()
            )
        );
        assert_eq!(fs::read(&source_file).unwrap(), b"source data");

        let source_link = src.join("source link");
        std::os::unix::fs::symlink(&source_file, &source_link).unwrap();
        let link_error = copy_leaf(&source_link, &invalid_dest, None, false).unwrap_err();
        assert!(link_error.downcast_ref::<std::io::Error>().is_some());
        assert_eq!(
            link_error.to_string(),
            format!("creating symlink '{}'", invalid_dest.display())
        );
        assert_eq!(fs::read_link(&source_link).unwrap(), source_file);
        assert_eq!(fs::read(&blocker).unwrap(), b"existing data");
    }

    #[test]
    fn test_classify_reflink_probe_maps_expected_errors() {
        assert!(classify_reflink_probe(Ok(())).unwrap());
        assert!(
            !classify_reflink_probe::<()>(Err(io::Error::from(ErrorKind::Unsupported))).unwrap()
        );
        assert!(
            !classify_reflink_probe::<()>(Err(io::Error::from(ErrorKind::CrossesDevices))).unwrap()
        );
        assert!(
            !classify_reflink_probe::<()>(Err(io::Error::from(ErrorKind::InvalidInput))).unwrap()
        );
        #[cfg(unix)]
        {
            let eperm = io::Error::from_raw_os_error(rustix::io::Errno::PERM.raw_os_error());
            assert!(!classify_reflink_probe::<()>(Err(eperm)).unwrap());
            let enotty = io::Error::from_raw_os_error(rustix::io::Errno::NOTTY.raw_os_error());
            assert!(!classify_reflink_probe::<()>(Err(enotty)).unwrap());
            let eacces = io::Error::from_raw_os_error(rustix::io::Errno::ACCESS.raw_os_error());
            assert!(classify_reflink_probe::<()>(Err(eacces)).is_err());
        }
        #[cfg(windows)]
        {
            // ERROR_INVALID_FUNCTION (1) is what NTFS/FAT32 return for unsupported FSCTLs.
            assert!(!classify_reflink_probe::<()>(Err(io::Error::from_raw_os_error(1))).unwrap());
            // ERROR_ACCESS_DENIED (5) must remain a real error.
            assert!(classify_reflink_probe::<()>(Err(io::Error::from_raw_os_error(5))).is_err());
        }
        assert!(classify_reflink_probe::<()>(Err(io::Error::other("io failure"))).is_err());
    }

    #[test]
    fn test_parent_dir_handles_bare_filename() {
        assert_eq!(parent_dir(Path::new("file.txt")), Path::new("."));
        assert_eq!(parent_dir(Path::new("dir/file.txt")), Path::new("dir"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_linux_fs_lacks_reflink_classifies_magic() {
        assert!(linux_fs_lacks_reflink(0xEF53)); // ext2/ext3/ext4
        assert!(linux_fs_lacks_reflink(0x0102_1994)); // tmpfs
        assert!(!linux_fs_lacks_reflink(0x9123_683E)); // btrfs
        assert!(!linux_fs_lacks_reflink(0x5846_5342)); // xfs
    }

    #[test]
    fn test_probe_reflink_cleans_up_temp_files_and_matches_reflink_only_mode() {
        let dir = crate::testing::test_tempdir();
        let src_dir = dir.path().join("src");
        let dest_dir = dir.path().join("dest");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();

        let supported = probe_reflink(&src_dir, &dest_dir).unwrap();
        assert_eq!(supports_reflink(&src_dir, &dest_dir).unwrap(), supported);
        assert_eq!(fs::read_dir(&src_dir).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&dest_dir).unwrap().count(), 0);

        let src_file = src_dir.join("data.bin");
        let dest_file = dest_dir.join("data.bin");
        fs::write(&src_file, b"hello").unwrap();

        // Without force: either clones (on CoW fs) or skips cleanly without creating dest.
        let res =
            copy_leaf_with_mode(&src_file, &dest_file, None, false, CopyMode::ReflinkOnly).unwrap();
        assert_eq!(res.is_some(), supported);
        assert_eq!(dest_file.exists(), supported);

        // With force over an existing file: either replaces atomically or skips leaving original intact.
        let existing_dest = dest_dir.join("existing.bin");
        fs::write(&existing_dest, b"original").unwrap();
        let forced =
            copy_leaf_with_mode(&src_file, &existing_dest, None, true, CopyMode::ReflinkOnly)
                .unwrap();
        assert_eq!(forced.is_some(), supported);
        let content = fs::read(&existing_dest).unwrap();
        assert_eq!(content == b"hello", supported);
        assert_eq!(content == b"original", !supported);

        // Missing directories surface the probe error. Elsewhere they also bypass
        // the read-only fast path, but Windows' volume check classifies a missing
        // path itself.
        let missing = dir.path().join("does-not-exist");
        let err = probe_reflink(&missing, &missing).unwrap_err();
        assert!(err.to_string().contains("probing reflink support"));
        #[cfg(not(windows))]
        {
            assert_eq!(check_reflink_support_readonly(&missing, &missing), None);
            let err = supports_reflink(&missing, &missing).unwrap_err();
            assert!(err.to_string().contains("probing reflink support"));
        }
    }

    #[test]
    fn test_reflink_only_copy_file_handles_force_skips_and_errors() {
        let dir = crate::testing::test_tempdir();
        let src = dir.path().join("src");
        fs::write(&src, b"new content").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&src, fs::Permissions::from_mode(0o751)).unwrap();
        }
        let src_meta = src.symlink_metadata().unwrap();

        // Non-force happy path clones directly into dest and preserves permissions.
        let out_direct = dir.path().join("direct");
        fs::create_dir(&out_direct).unwrap();
        let dest_direct = out_direct.join("dest");
        let res = reflink_only_copy_file(&src, &dest_direct, &src_meta, false, |s, d| {
            fs::copy(s, d).map(|_| ())
        })
        .unwrap();
        assert_eq!(res, Some(DataCopy::Reflinked));
        assert_eq!(fs::read(&dest_direct).unwrap(), b"new content");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&dest_direct).unwrap().permissions().mode() & 0o777,
                0o751
            );
        }

        // Force happy path stages beside dest, replaces existing content atomically,
        // and leaves no temp files behind.
        let out_force = dir.path().join("force");
        fs::create_dir(&out_force).unwrap();
        let dest_force = out_force.join("dest");
        fs::write(&dest_force, b"old content").unwrap();
        let res = reflink_only_copy_file(&src, &dest_force, &src_meta, true, |s, d| {
            fs::copy(s, d).map(|_| ())
        })
        .unwrap();
        assert_eq!(res, Some(DataCopy::Reflinked));
        assert_eq!(fs::read(&dest_force).unwrap(), b"new content");
        assert_eq!(fs::read_dir(&out_force).unwrap().count(), 1);

        // Force + per-file unsupported (e.g. btrfs nodatacow EINVAL or nested mount EXDEV):
        // skips cleanly, preserves existing destination, leaves no temp files.
        fs::write(&dest_force, b"keep me").unwrap();
        for kind in [ErrorKind::InvalidInput, ErrorKind::CrossesDevices] {
            let res = reflink_only_copy_file(&src, &dest_force, &src_meta, true, |_, _| {
                Err(io::Error::from(kind))
            })
            .unwrap();
            assert_eq!(res, None);
            assert_eq!(fs::read(&dest_force).unwrap(), b"keep me");
            assert_eq!(fs::read_dir(&out_force).unwrap().count(), 1);
        }

        // Non-force + unsupported skips cleanly without creating dest.
        let dest_absent = out_direct.join("never-created");
        let res = reflink_only_copy_file(&src, &dest_absent, &src_meta, false, |_, _| {
            Err(io::Error::from(ErrorKind::Unsupported))
        })
        .unwrap();
        assert_eq!(res, None);
        assert!(!dest_absent.exists());

        // Non-force + AlreadyExists skips cleanly.
        let res = reflink_only_copy_file(&src, &dest_direct, &src_meta, false, |_, _| {
            Err(io::Error::from(ErrorKind::AlreadyExists))
        })
        .unwrap();
        assert_eq!(res, None);

        // Vanished source (NotFound) skips cleanly in both non-force and force modes,
        // never deleting an existing destination.
        let res = reflink_only_copy_file(&src, &dest_force, &src_meta, true, |_, _| {
            Err(io::Error::from(ErrorKind::NotFound))
        })
        .unwrap();
        assert_eq!(res, None);
        assert_eq!(fs::read(&dest_force).unwrap(), b"keep me");

        // Operational error (EACCES) surfaces as Err AND still leaves dest intact under force.
        let err = reflink_only_copy_file(&src, &dest_force, &src_meta, true, |_, _| {
            Err(io::Error::from(ErrorKind::PermissionDenied))
        })
        .unwrap_err();
        assert!(err.to_string().contains("copying"));
        assert_eq!(fs::read(&dest_force).unwrap(), b"keep me");
        assert_eq!(fs::read_dir(&out_force).unwrap().count(), 1);

        // Persist error under force (dest is a directory) surfaces as Err and cleans up the temp file.
        let out_persist_err = dir.path().join("persist-err");
        fs::create_dir(&out_persist_err).unwrap();
        let dest_dir = out_persist_err.join("dest-dir");
        fs::create_dir(&dest_dir).unwrap();
        let err = reflink_only_copy_file(&src, &dest_dir, &src_meta, true, |s, d| {
            fs::copy(s, d).map(|_| ())
        })
        .unwrap_err();
        assert!(err.to_string().contains("copying"));
        assert!(dest_dir.is_dir());
        assert_eq!(fs::read_dir(&out_persist_err).unwrap().count(), 1);
    }
}
