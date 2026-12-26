//! Worktrunk's private temporary directories, and the sweep that removes the
//! ones a process left behind.
//!
//! Three kinds of directory live in the system temp directory, or under a Git
//! directory when that is unavailable:
//!
//! - `worktrunk-temp-index-*` holds a copy of a worktree's index (`TempIndex`),
//!   so staging leaves the real index unchanged.
//! - `worktrunk-list-objects-*` is the object database `wt list` writes its
//!   merge probes' objects into (`Repository::redirect_objects_for_observation`).
//! - `worktrunk-merge-*` is where a merge probe that runs merge drivers has git
//!   write their input files (`Repository::text_merge_adds_to_target`).
//!
//! Each directory holds an `owner` file that its process keeps locked, and
//! dropping the [`OwnedTempDir`] removes the directory. A process that exits
//! without dropping it leaves the directory behind: a crash, or a `wt list`
//! that exits with tasks still running, since those tasks hold the object
//! database. So the first [`OwnedTempDir::create`] in each process sweeps the
//! system temp directory, and one that falls back to a Git directory sweeps
//! that. The sweep removes a directory once it is an hour old and its owner
//! file is unlocked or missing. An object database from before owner files has
//! none.
//!
//! The hour is the grace period of a `wt _merge-tree-probe` that outlives
//! `wt list`: it goes on writing into the object database after `wt` exits and
//! releases the lock. A probe still running an hour after the directory was
//! made can lose it, and then records nothing; the next list runs it again.

use std::fs::{DirEntry, File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::Context;
use strum::IntoEnumIterator;

/// How old an unlocked directory must be before [`sweep`] removes it.
const MAX_AGE: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Copy, strum::EnumIter)]
pub(super) enum TempDirKind {
    Index,
    ListObjects,
    Merge,
}

impl TempDirKind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Index => "worktrunk-temp-index-",
            Self::ListObjects => "worktrunk-list-objects-",
            Self::Merge => "worktrunk-merge-",
        }
    }

    /// The directory and the two places [`OwnedTempDir::create`] tries.
    fn description(self) -> &'static str {
        match self {
            Self::Index => "temporary index in the system temp directory or Git directory",
            Self::ListObjects => {
                "temporary object database in the system temp directory or Git common directory"
            }
            Self::Merge => {
                "temporary merge directory in the system temp directory or Git common directory"
            }
        }
    }
}

/// Pathspecs for every file under the current directory except those in
/// Worktrunk's temporary directories.
///
/// The `.gitignore` inside each directory is absent while the directory is
/// being created or removed, so a listing that runs alongside another
/// command's temporary index, when the system temp directory is inside a
/// worktree, depends on these names instead. A caller removes an inherited
/// `GIT_LITERAL_PATHSPECS`, which would disable the exclusions.
pub(super) fn pathspecs_without_temp_dirs() -> impl Iterator<Item = String> {
    std::iter::once(".".to_string())
        .chain(TempDirKind::iter().map(|kind| format!(":(exclude,glob)**/{}*/**", kind.prefix())))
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
    /// `fallback`, a Git directory, when that fails. The sweep reads the whole
    /// directory, so keep the first call off the path to a command's first
    /// output.
    pub(super) fn create(kind: TempDirKind, fallback: &Path) -> anyhow::Result<Self> {
        // Parallel callers don't wait for the one doing this sweep.
        static SWEPT: AtomicBool = AtomicBool::new(false);
        if !SWEPT.swap(true, Ordering::Relaxed) {
            sweep(&std::env::temp_dir());
        }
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
                builder.tempdir_in(fallback).context(format!(
                    "Failed to create {}; system temp error: {temp_error}",
                    kind.description()
                ))?
            }
        };
        // When the system temp directory is inside a worktree, this keeps the
        // directory out of Git's untracked files, as a virtualenv's does.
        std::fs::write(directory.path().join(".gitignore"), "*\n")
            .context("Failed to create temporary directory .gitignore")?;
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

/// Remove the directories in `dir` that a process left behind (see the module
/// docs). Best-effort: a failure is logged at debug level.
fn sweep(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.filter_map(Result::ok) {
        let Some(kind) = entry
            .file_name()
            .to_str()
            .and_then(|name| TempDirKind::iter().find(|kind| name.starts_with(kind.prefix())))
        else {
            continue;
        };
        let expired = entry
            .metadata()
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= MAX_AGE);
        if !expired {
            continue;
        }
        if let Err(error) = remove_abandoned(&entry, kind) {
            tracing::debug!("Failed to remove stale {}: {error}", entry.path().display());
        }
    }
}

fn remove_abandoned(entry: &DirEntry, kind: TempDirKind) -> io::Result<()> {
    let path = entry.path();
    if !entry.file_type()?.is_dir() {
        // Before each index had a directory, it was a flat file, which goes by
        // age alone. Worktrunk makes no other file here.
        return match kind {
            TempDirKind::Index => std::fs::remove_file(path),
            TempDirKind::ListObjects | TempDirKind::Merge => Ok(()),
        };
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
            ("worktrunk-list-objects-file", old),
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
                "worktrunk-list-objects-file",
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
