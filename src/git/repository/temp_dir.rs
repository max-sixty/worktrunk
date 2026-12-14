//! Worktrunk's private temporary directories, and the sweep that removes the
//! ones a process left behind.
//!
//! Two kinds of directory live in the system temp directory, or under a Git
//! directory when that is unavailable:
//!
//! - `worktrunk-temp-index-*` holds a copy of a worktree's index (`TempIndex`),
//!   so staging leaves the real index unchanged.
//! - `worktrunk-list-objects-*` is the object database `wt list` writes its
//!   merge probes' objects into (`Repository::redirect_objects_for_observation`).
//!
//! Each directory holds an `owner` file that its process keeps locked, and
//! dropping the [`OwnedTempDir`] removes the directory. A process that exits
//! without dropping it leaves the directory behind: a crash, or a `wt list`
//! that exits with tasks still running, since those tasks hold the object
//! database. [`sweep`] removes a directory once it is an hour old and its owner
//! file is unlocked or missing. An object database from before owner files has
//! none.
//!
//! The hour also covers a `wt _merge-tree-probe` that outlives `wt list`. It
//! goes on writing into the object database after `wt` exits and releases the
//! lock, and needs the directory only until its merge finishes.

use std::fs::{DirEntry, File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::Context;

/// How old an unlocked directory must be before [`sweep`] removes it.
const MAX_AGE: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Copy)]
pub(super) enum TempDirKind {
    Index,
    ListObjects,
}

impl TempDirKind {
    const ALL: [Self; 2] = [Self::Index, Self::ListObjects];

    pub(super) fn prefix(self) -> &'static str {
        match self {
            Self::Index => "worktrunk-temp-index-",
            Self::ListObjects => "worktrunk-list-objects-",
        }
    }

    /// The directory and the two places [`OwnedTempDir::create`] tries.
    fn description(self) -> &'static str {
        match self {
            Self::Index => "temporary index in the system temp directory or Git directory",
            Self::ListObjects => {
                "temporary object database in the system temp directory or Git common directory"
            }
        }
    }
}

/// A private temporary directory and the locked owner file that marks it in
/// use. Dropping it removes the directory.
#[derive(Debug)]
pub(super) struct OwnedTempDir {
    // Field drop order removes the directory before releasing its owner lock.
    directory: tempfile::TempDir,
    _owner: File,
}

impl OwnedTempDir {
    /// Create a `kind` directory in the system temp directory, or in
    /// `fallback`, a Git directory, when that fails. Only the system temp
    /// directory is swept for every process, so a fallback creation sweeps
    /// `fallback` first.
    pub(super) fn create(kind: TempDirKind, fallback: &Path) -> anyhow::Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(kind.prefix());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = match builder.tempdir() {
            Ok(directory) => directory,
            Err(temp_error) => {
                sweep(fallback);
                builder.tempdir_in(fallback).with_context(|| {
                    format!(
                        "Failed to create {}; system temp error: {temp_error}",
                        kind.description()
                    )
                })?
            }
        };
        let owner = File::create_new(directory.path().join("owner"))
            .context("Failed to create temporary directory owner")?;
        owner
            .lock()
            .context("Failed to lock temporary directory owner")?;
        Ok(Self {
            directory,
            _owner: owner,
        })
    }

    pub(super) fn path(&self) -> &Path {
        self.directory.path()
    }
}

/// Sweep the system temp directory, at most once per process. Reads the whole
/// directory, so callers keep it off the path to a command's first output.
pub fn sweep_abandoned_temp_dirs() {
    static SWEPT: AtomicBool = AtomicBool::new(false);
    if !SWEPT.swap(true, Ordering::Relaxed) {
        sweep(&std::env::temp_dir());
    }
}

/// Remove the directories in `dir` that a process left behind (see the module
/// docs). Flat `worktrunk-temp-index-*` files, from before each index had a
/// directory, go by age alone. Best-effort: a failure is logged at debug level.
pub(super) fn sweep(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.filter_map(Result::ok) {
        if !entry.file_name().to_str().is_some_and(|name| {
            TempDirKind::ALL
                .iter()
                .any(|kind| name.starts_with(kind.prefix()))
        }) {
            continue;
        }
        let expired = entry
            .metadata()
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= MAX_AGE);
        if !expired {
            continue;
        }
        if let Err(error) = remove_abandoned(&entry) {
            tracing::debug!("Failed to remove stale {}: {error}", entry.path().display());
        }
    }
}

fn remove_abandoned(entry: &DirEntry) -> io::Result<()> {
    let path = entry.path();
    if !entry.file_type()?.is_dir() {
        return std::fs::remove_file(path);
    }
    match OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.join("owner"))
    {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        owner => match owner?.try_lock() {
            Err(TryLockError::WouldBlock) => return Ok(()),
            result => result.map_err(io::Error::from)?,
        },
    }
    std::fs::remove_dir_all(path)
}

#[cfg(test)]
mod tests {
    use super::{MAX_AGE, sweep};
    use std::time::{Duration, SystemTime};

    fn remaining(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn sweep_removes_old_flat_indexes_only() {
        let dir = crate::testing::test_tempdir();
        let now = SystemTime::now();
        let old = now - MAX_AGE - Duration::from_secs(60);
        for (name, modified) in [
            ("worktrunk-temp-index-old", old),
            ("worktrunk-temp-index-old.lock", old),
            ("worktrunk-temp-index-recent", now),
            ("worktrunk-temp-index-future", now + MAX_AGE),
            ("unrelated", old),
        ] {
            let file = std::fs::File::create(dir.path().join(name)).unwrap();
            file.set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
        }

        sweep(dir.path());
        assert_eq!(
            remaining(dir.path()),
            [
                "unrelated",
                "worktrunk-temp-index-future",
                "worktrunk-temp-index-recent",
            ]
        );
        sweep(&dir.path().join("missing"));
    }

    #[cfg(unix)]
    #[test]
    fn sweep_removes_old_directories_once_their_owner_is_released() {
        let dir = crate::testing::test_tempdir();
        let make_dir = |name: &str, modified: SystemTime, owned: bool| {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.join("ab")).unwrap();
            std::fs::write(path.join("ab/object"), "object").unwrap();
            let owner = owned.then(|| {
                let owner = std::fs::File::create_new(path.join("owner")).unwrap();
                owner.lock().unwrap();
                owner
            });
            std::fs::File::open(&path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
            owner
        };
        let owner = make_dir("worktrunk-temp-index-owned", SystemTime::UNIX_EPOCH, true).unwrap();
        // Object databases from before owner files have none.
        make_dir("worktrunk-list-objects-old", SystemTime::UNIX_EPOCH, false);
        make_dir("worktrunk-list-objects-recent", SystemTime::now(), false);

        sweep(dir.path());
        assert_eq!(
            remaining(dir.path()),
            [
                "worktrunk-list-objects-recent",
                "worktrunk-temp-index-owned"
            ]
        );
        assert!(
            dir.path()
                .join("worktrunk-temp-index-owned/ab/object")
                .exists()
        );
        // Parallel tests can fork with this descriptor before the child execs.
        // Explicitly unlock: closing our copy need not release the child's.
        owner.unlock().unwrap();
        sweep(dir.path());
        assert_eq!(remaining(dir.path()), ["worktrunk-list-objects-recent"]);
    }
}
