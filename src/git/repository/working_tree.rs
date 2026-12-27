//! WorkingTree - a borrowed handle for worktree-specific git operations.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::Context;
use dashmap::mapref::entry::Entry;
use path_slash::PathExt as _;

use crate::path::{canonicalize_with_parents, format_path_for_display, paths_match};
use crate::shell_exec::Cmd;
use crate::styling::{eprintln, hint_message, suggest_command};
use color_print::cformat;
use dunce::canonicalize;

use super::temp_dir::{OwnedTempDir, TempDirKind, pathspecs_without_temp_dirs};
use super::{GitError, LineDiff, Repository, WorktreeInfo};
use crate::git::{CommandError, NULL_OID, PlumbingDiff, rebase_branch};

/// Whether `git status --porcelain` (line-oriented or `-z`) output contains an
/// untracked directory entry (`?? .../`), the only shape that can hold an
/// untracked nested worktree.
fn status_lists_untracked_directory(stdout: &[u8]) -> bool {
    stdout.split(|&b| b == b'\n' || b == b'\0').any(|record| {
        // Git quotes an unusual name unless `-z` is passed.
        record.starts_with(b"?? ") && (record.ends_with(b"/") || record.ends_with(b"/\""))
    })
}

fn status_lines(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

fn refuse_dirty(
    dirty_files: Vec<String>,
    action: &str,
    branch: Option<&str>,
    force_hint: bool,
) -> anyhow::Result<()> {
    if dirty_files.is_empty() {
        return Ok(());
    }
    Err(GitError::UncommittedChanges {
        action: Some(action.into()),
        branch: branch.map(String::from),
        force_hint,
        dirty_files,
    }
    .into())
}

/// A safety backup: an immutable snapshot of uncommitted changes and the ref
/// whose reflog retains it. The backup commit's parent is the HEAD the changes
/// sat on — the pre-squash tip for a squash, the removed tip for a removal.
#[derive(Debug)]
pub struct SafetyBackup {
    pub sha: String,
    pub ref_name: String,
}

impl SafetyBackup {
    /// Format where the backup went and the command that recovers it.
    pub fn format_recovery_hints(&self, repo: &Repository) -> anyhow::Result<String> {
        let short_sha = repo.short_sha(&self.sha)?;
        let command = suggest_command(
            "switch",
            &[&format!("recovery/{short_sha}")],
            &["--create", "--base", &self.sha, "--no-hooks"],
        );
        Ok(format!(
            "{}\n{}",
            hint_message(cformat!(
                "Backup created @ <underline>{}</> ({short_sha})",
                self.ref_name
            )),
            hint_message(cformat!(
                "To recover in a new worktree, run <underline>{command}</>"
            )),
        ))
    }

    /// Print where the backup went and the command that recovers it.
    pub fn print_recovery_hints(&self, repo: &Repository) -> anyhow::Result<()> {
        eprintln!("{}", self.format_recovery_hints(repo)?);
        Ok(())
    }
}

/// A git operation a worktree is partway through, detected from the state files
/// git writes under its git dir (`MERGE_HEAD`, `rebase-merge/`, `BISECT_LOG`, …).
///
/// Produced by [`WorkingTree::operation_in_progress`]. Detection only: it
/// reports what git left on disk and deliberately maps nothing to a remedy.
/// `git status` already names the operation and the way out of it, in git's own
/// words and git's own translations, including states worktrunk has no variant
/// for, so a table here would only be a second copy to keep current with git.
///
/// Structured rather than a display string so [`Rebase`](Self::Rebase) can be
/// recognized without matching on user-visible text. The `strum` name is the
/// `wt list --format=json` value for the operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum InProgressOperation {
    Merge,
    /// Rebase, from either backend. `git am` shares the am backend's
    /// `rebase-apply` directory and lands here too, which costs nothing: the
    /// only caller that cares is classifying a rebase worktrunk itself just
    /// started, and this gate stops that from happening during an am session.
    Rebase,
    CherryPick,
    Revert,
    Bisect,
}

/// The operation a queued sequencer belongs to, or `None` when nothing is
/// queued.
///
/// `git cherry-pick`/`git revert` over several commits keep the remaining
/// instructions in `sequencer/todo`, one `<command> <sha> <subject>` line each,
/// and delete the directory once the sequence finishes or is aborted. Reading
/// the first line mirrors git's own `sequencer_get_last_command`, which is how
/// `git status` reports a sequence whose stopped pick was committed by hand.
///
/// Only cherry-pick and revert write this file — a rebase has its own todo
/// under `rebase-merge/` — so an unrecognized first word means the file isn't a
/// sequence worktrunk should read, and it reports nothing rather than guessing.
fn sequencer_operation(git_dir: &Path) -> Option<InProgressOperation> {
    let todo = std::fs::read_to_string(git_dir.join("sequencer").join("todo")).ok()?;
    match todo.split_whitespace().next()? {
        "pick" => Some(InProgressOperation::CherryPick),
        "revert" => Some(InProgressOperation::Revert),
        _ => None,
    }
}

/// The working tree a `gitdir` file records, read from the directory holding it.
///
/// The file holds the path of that working tree's `.git`, absolute or relative to
/// the directory it sits in — git writes the relative form under
/// `worktree.useRelativePaths` and resolves either, so both are ordinary. Its
/// parent is the working tree, which is the half of git's `validate_worktree`
/// that reads from the registration side.
///
/// Two directories hold one: a `<common>/worktrees/<id>` registration, and the
/// common dir itself when `git worktree repair` has written the main worktree's
/// backlink there (`Repository::separate_git_dir_work_tree`). The format is the
/// same, so one reader answers for both.
///
/// Resolved through [`canonicalize_with_parents`], which normalizes the `..`
/// chain a relative entry leaves behind even though the directory it names may
/// no longer exist — the case the caller is usually asking about, and the path it
/// then shows the user. Normalizing rewrites spellings only, so it cannot make
/// two directories compare equal.
pub(super) fn registration_worktree_path(registration: &Path) -> std::io::Result<PathBuf> {
    let content = std::fs::read(registration.join("gitdir"))?;
    let recorded = super::super::git_path_from_file(&content)?;
    let mut absolute = if recorded.is_relative() {
        registration.join(recorded)
    } else {
        recorded
    };
    // Git accepts a checkout path directly or its `.git` entry.
    if absolute.file_name() == Some(std::ffi::OsStr::new(".git")) {
        absolute.pop();
    }
    Ok(canonicalize_with_parents(&absolute))
}

/// The git operation the worktree whose git dir is `git_dir` is partway
/// through, if any.
///
/// Reads the state files git writes under that git dir, in the order
/// [`git status`](https://git-scm.com/docs/git-status) consults them, so the
/// answer tracks what git itself calls "in progress". Takes the git dir rather
/// than a worktree because a stale worktree's registration is still asked,
/// after its `.git` file — the usual route to that dir — has gone.
pub(super) fn operation_in_progress_at(git_dir: &Path) -> Option<InProgressOperation> {
    if git_dir.join("MERGE_HEAD").exists() {
        return Some(InProgressOperation::Merge);
    }

    // `rebase-merge` (interactive/merge backend) and `rebase-apply` (am
    // backend, also used by `git am`) are mutually exclusive; either one
    // means commits are mid-replay.
    if git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists() {
        return Some(InProgressOperation::Rebase);
    }

    if git_dir.join("CHERRY_PICK_HEAD").exists() {
        return Some(InProgressOperation::CherryPick);
    }

    if git_dir.join("REVERT_HEAD").exists() {
        return Some(InProgressOperation::Revert);
    }

    // The two `_HEAD` files above exist only while a single pick is
    // stopped: resolving one with `git commit` instead of `--continue`
    // removes it and leaves the rest of the sequence queued, which git
    // still reports as in progress.
    if let Some(operation) = sequencer_operation(git_dir) {
        return Some(operation);
    }

    if git_dir.join("BISECT_LOG").exists() {
        return Some(InProgressOperation::Bisect);
    }

    None
}

/// Typed snapshot returned by [`WorkingTree::prewarm_info`].
///
/// Mirrors what the batched `git rev-parse` actually resolved so callers can
/// read the data directly instead of round-tripping through the per-field
/// cache accessors. `prewarm_info` still primes the process-wide
/// `WORKTREE_ROOTS`, `GIT_DIRS`, and `CURRENT_BRANCHES` maps so later calls
/// to [`WorkingTree::branch`], [`WorkingTree::root`], and
/// [`WorkingTree::git_dir`] remain single cache hits. HEAD SHA is not cached:
/// `wt merge` and similar commands move HEAD mid-run, and a stale cached SHA
/// would surface in template variables (`{{ commit }}`) for hooks that fire
/// after the move. [`WorkingTree::head_sha`] always reads fresh.
///
/// When `is_inside` is false every other field is `None` — nothing else ran.
/// When `is_inside` is true, `root` lands unconditionally and `git_dir` lands
/// unless canonicalization failed or the batch framing was ambiguous.
/// `current_branch` is only populated when
/// the whole batch succeeded; on unborn HEAD it stays `None` and the
/// per-accessor fallback paths handle the symbolic-ref lookup.
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct WorkingTreeGitInfo {
    /// Whether this path sits inside a git work tree (false for bare repo roots).
    pub is_inside: bool,
    /// Canonicalized top-level directory. Always `Some` when `is_inside`.
    pub root: Option<PathBuf>,
    /// Canonicalized git directory (may differ from common dir in linked
    /// worktrees). `None` when canonicalization or batch framing failed.
    pub git_dir: Option<PathBuf>,
    /// Current branch: outer `Some(Some(name))` on a branch, `Some(None)`
    /// detached. `None` when HEAD was unresolvable (unborn branch) or outside
    /// a work tree, or the batch framing was ambiguous.
    pub current_branch: Option<Option<String>>,
}

/// Get a short display name for a path, used in logging context.
pub fn path_to_logging_context(path: &Path) -> String {
    if path.to_str() == Some(".") {
        ".".to_string()
    } else {
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(".")
            .to_string()
    }
}

/// A borrowed handle for running git commands in a specific worktree.
///
/// This type borrows a [`Repository`] and holds a path to a specific worktree.
/// All worktree-specific operations (like `branch`, `is_dirty`) are on this type.
///
/// For an owned equivalent that can be cloned across threads, see [`super::super::BranchRef`].
///
/// # Examples
///
/// ```no_run
/// use worktrunk::git::Repository;
///
/// let repo = Repository::current()?;
/// let wt = repo.current_worktree();
///
/// // Worktree-specific operations
/// let _ = wt.is_dirty();
/// let _ = wt.branch();
///
/// // View at a different worktree
/// let _other = repo.worktree_at("/path/to/other/worktree");
/// # Ok::<(), anyhow::Error>(())
/// ```
#[derive(Debug)]
#[must_use]
pub struct WorkingTree<'a> {
    pub(super) repo: &'a Repository,
    pub(super) path: PathBuf,
}

impl<'a> WorkingTree<'a> {
    /// Get a reference to the repository this worktree belongs to.
    pub fn repo(&self) -> &Repository {
        self.repo
    }

    /// Get the path this WorkingTree was created with.
    ///
    /// Returns the canonicalized form when the input passed to `worktree_at()`
    /// (or the Repository's discovery path, for `current_worktree()`) exists
    /// on disk; otherwise returns the raw input. So on macOS, a temp path
    /// like `/tmp/foo` may surface here (and to hook template variables) as
    /// `/private/tmp/foo`.
    ///
    /// For the canonical git-determined root, use [`root()`](Self::root) instead.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Run a git command in this worktree and return stdout.
    pub fn run_command(&self, args: &[&str]) -> anyhow::Result<String> {
        Ok(String::from_utf8_lossy(&self.run_command_bytes(args)?).into_owned())
    }

    /// Run a git command in this worktree and return stdout without decoding paths.
    pub fn run_command_bytes(&self, args: &[&str]) -> anyhow::Result<Vec<u8>> {
        let output = self.run_command_output(args)?;

        if !output.status.success() {
            return Err(CommandError::from_failed_output("git", args, &output).into());
        }

        Ok(output.stdout)
    }

    /// Run a git command in this worktree and return the raw Output.
    ///
    /// Use this when you need to check exit codes directly (e.g., for commands
    /// where non-zero exit is not an error condition).
    ///
    /// Scrubs the inherited git-discovery vars
    /// ([`INHERITED_GIT_PATH_VARS`](crate::shell_exec::INHERITED_GIT_PATH_VARS)).
    /// This call relocates git into `self.path`; those vars are pinned to
    /// the *invoking* worktree when `wt` runs with an inherited `GIT_DIR`
    /// (a `!wt` git alias from a linked worktree is one source, and git
    /// exports discovery vars to the hooks it spawns), so forwarding them
    /// makes `status`, `rev-parse --git-dir`, and `read-tree` operate on the
    /// wrong tree. A redirected repository's own `GIT_OBJECT_DIRECTORY` is
    /// unaffected: `with_object_store_env` sets it after the scrub, and `Cmd`
    /// applies env mutations in call order. Repo-level
    /// [`Repository::run_command`] keeps the inherited context on purpose.
    pub fn run_command_output(&self, args: &[&str]) -> anyhow::Result<std::process::Output> {
        self.git_command(args)
            .run()
            .with_context(|| format!("Failed to execute: git {}", args.join(" ")))
    }

    /// The `git` command [`Self::run_command_output`] runs, unexecuted.
    fn git_command(&self, args: &[&str]) -> Cmd {
        self.repo.with_object_store_env(
            Cmd::new("git")
                .args(args.iter().copied())
                .current_dir(&self.path)
                .context(path_to_logging_context(&self.path))
                .scrub_git_discovery_env(),
        )
    }

    // =========================================================================
    // Worktree-specific methods
    // =========================================================================

    /// Pre-warm the worktree caches with a single batched `git rev-parse` and
    /// return a snapshot of what it resolved.
    ///
    /// Folds four rev-parse selectors that would otherwise fire as separate
    /// forks during alias/hook dispatch (`--is-inside-work-tree` from
    /// [`Repository::project_config_path`], plus [`Self::root`], [`Self::git_dir`],
    /// and [`Self::branch`]) into one. HEAD SHA is intentionally NOT batched
    /// here: it moves mid-command (`wt merge`'s rebase, `wt step commit`,
    /// hook-emitted commits), so caching invites stale reads in template
    /// expansion. [`Self::head_sha`] forks fresh on each call.
    ///
    /// `--show-toplevel` and `--git-dir` succeed even on unborn branches —
    /// rev-parse prints them before HEAD errors — so `root`/`git_dir` are
    /// cached unless a newline makes the batch framing ambiguous. `current_branch` is only
    /// populated when the whole batch succeeded, so [`Self::branch`]'s
    /// `symbolic-ref` fallback still handles genuine unborn HEADs. On unborn
    /// the symbolic-full-name line lands as a fallback literal "HEAD", which
    /// would be indistinguishable from detached HEAD without the exit status.
    ///
    /// Idempotent across the whole process (for paths inside a work tree):
    /// once `WORKTREE_ROOTS` is primed — by this method, by
    /// [`Repository::prewarm`], or by [`Self::root`] — subsequent calls (even
    /// from other `Repository` instances) reconstruct the snapshot from the
    /// process-wide maps without spawning a subprocess. Bare-repo roots and
    /// paths outside any work tree intentionally aren't memoized; repeat
    /// calls there re-run the batch, but such callers typically invoke
    /// `prewarm_info` only once.
    ///
    /// [`Repository::project_config_path`]: super::Repository::project_config_path
    /// [`Repository::prewarm`]: super::Repository::prewarm
    pub fn prewarm_info(&self) -> anyhow::Result<WorkingTreeGitInfo> {
        // Fast path: `WORKTREE_ROOTS` only lands on confirmed toplevels (both
        // `root()` and this method skip the cache on failure), so its presence
        // means we've already resolved this path as inside a work tree —
        // reconstruct the snapshot from the caches instead of spawning another
        // `git rev-parse`. Fields with no cache entry stay `None`, matching
        // the semantics of a freshly-run batch on unborn HEAD (where
        // `current_branch` never lands).
        if let Some(root) = super::WORKTREE_ROOTS.get(&self.path).map(|e| e.clone()) {
            return Ok(WorkingTreeGitInfo {
                is_inside: true,
                root: Some(root),
                git_dir: super::GIT_DIRS.get(&self.path).map(|e| e.clone()),
                current_branch: super::CURRENT_BRANCHES.get(&self.path).map(|e| e.clone()),
            });
        }

        let output = self.run_command_output(&[
            "rev-parse",
            "--is-inside-work-tree",
            "--show-toplevel",
            "--git-dir",
            "--symbolic-full-name",
            "HEAD",
        ])?;
        let is_inside = output.stdout.starts_with(b"true\n");
        if !is_inside {
            return Ok(WorkingTreeGitInfo::default());
        }
        let Some(fields) = super::rev_parse_fields(&output, 4) else {
            return Ok(WorkingTreeGitInfo {
                is_inside,
                root: Some(self.root()?),
                ..WorkingTreeGitInfo::default()
            });
        };
        let mut fields = fields.into_iter().skip(1);
        let root = if let Some(root) = fields
            .next()
            .and_then(|raw| canonicalize(super::git_path_from_bytes(raw).ok()?).ok())
        {
            super::WORKTREE_ROOTS
                .entry(self.path.clone())
                .or_insert_with(|| root.clone());
            root
        } else {
            self.root()?
        };
        let git_dir = fields.next().and_then(|raw| {
            let path = super::git_path_from_bytes(raw).ok()?;
            let absolute = if path.is_relative() {
                self.path.join(path)
            } else {
                path
            };
            let resolved = canonicalize(absolute).ok()?;
            super::GIT_DIRS
                .entry(self.path.clone())
                .or_insert_with(|| resolved.clone());
            Some(resolved)
        });
        let current_branch = if output.status.success() {
            fields
                .next()
                .and_then(|raw| std::str::from_utf8(raw).ok())
                .map(|raw| {
                    let branch = raw.strip_prefix("refs/heads/").map(str::to_owned);
                    super::CURRENT_BRANCHES
                        .entry(self.path.clone())
                        .or_insert_with(|| branch.clone());
                    branch
                })
        } else {
            None
        };

        Ok(WorkingTreeGitInfo {
            is_inside: true,
            root: Some(root),
            git_dir,
            current_branch,
        })
    }

    /// Get the branch checked out in this worktree, or None if in detached HEAD state.
    ///
    /// Result is cached process-wide in `CURRENT_BRANCHES` (keyed by worktree
    /// path). A git failure also reads as `None` and is cached the same way;
    /// this never returns `Err`.
    pub fn branch(&self) -> anyhow::Result<Option<String>> {
        match super::CURRENT_BRANCHES.entry(self.path.clone()) {
            Entry::Occupied(e) => Ok(e.get().clone()),
            Entry::Vacant(e) => Ok(e.insert(self.read_branch()).clone()),
        }
    }

    /// The branch HEAD names, read from git rather than the
    /// `CURRENT_BRANCHES` cache. `None` when HEAD is detached or git fails.
    fn read_branch(&self) -> Option<String> {
        // rev-parse --symbolic-full-name returns "refs/heads/<branch>" on a branch,
        // or "HEAD" when detached. Fails on unborn branches (no commits yet),
        // so fall back to symbolic-ref which works in all cases except detached HEAD.
        match self.run_command(&["rev-parse", "--symbolic-full-name", "HEAD"]) {
            Ok(stdout) => stdout.trim().strip_prefix("refs/heads/").map(str::to_owned),
            Err(_) => self
                .run_command(&["symbolic-ref", "--short", "HEAD"])
                .ok()
                .map(|s| s.trim().to_owned()),
        }
    }

    /// Get the HEAD commit SHA for this worktree, or `None` on an unborn branch.
    ///
    /// Always reads fresh via `git rev-parse --verify HEAD` — HEAD moves mid-command in
    /// any flow that commits, rebases, or merges, and a cached SHA would
    /// surface stale in template variables (`{{ commit }}`) for hooks that
    /// fire after the move. The fork is cheap (~5 ms) and only fires on the
    /// few paths that need a HEAD SHA. A detached HEAD resolves to its
    /// SHA. `--quiet` exits 1 only when HEAD names no commit; any other
    /// failure, such as a killed `git`, is an error rather than evidence of
    /// an unborn branch, since a caller like [`Self::create_removal_backup`]
    /// would otherwise drop the branch tip.
    pub fn head_sha(&self) -> anyhow::Result<Option<String>> {
        const ARGS: [&str; 5] = [
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            "HEAD",
        ];
        let output = self.run_command_output(&ARGS)?;
        match output.status.code() {
            Some(0) => Ok(Some(
                String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            )),
            Some(1) => Ok(None),
            _ => Err(CommandError::from_failed_output("git", &ARGS, &output).into()),
        }
    }

    /// The tree-ish the index is compared against for staged changes: HEAD,
    /// or the empty tree on an unborn branch. Plumbing (`diff-index --cached`)
    /// needs this spelled out; porcelain `git diff --cached` picks it itself.
    pub fn index_base(&self) -> anyhow::Result<String> {
        self.repo.index_base_for(self.head_sha()?)
    }

    /// This worktree's entry in [`Repository::list_worktrees`], read from its
    /// own git dir, so the cost doesn't grow with the repository's other
    /// worktrees.
    ///
    /// `None` when the listing has no entry for this directory: it belongs to
    /// another repository, it is a bare repository, or the registration behind
    /// its `.git` names another path (a copied checkout). An entry this finds
    /// is never prunable, since git resolved the directory through the `.git`
    /// its registration names.
    pub fn worktree_info(&self) -> anyhow::Result<Option<WorktreeInfo>> {
        let git_dir = self.git_dir()?;
        let listed = if git_dir != self.repo.git_common_dir() {
            self.repo.registered_path(&git_dir)
        } else if self.repo.is_bare()? {
            None
        } else {
            Some(self.repo.repo_path()?.to_path_buf())
        };
        let root = self.root()?;
        let Some(path) = listed.filter(|path| paths_match(path, &root)) else {
            return Ok(None);
        };

        let head_branch = self.branch()?;
        Ok(Some(WorktreeInfo {
            path,
            head: self.head_sha()?.unwrap_or_else(|| NULL_OID.to_string()),
            bare: false,
            detached: head_branch.is_none(),
            branch: head_branch.or_else(|| rebase_branch(&git_dir)),
            locked: self.lock_reason()?.map(Option::unwrap_or_default),
            prunable: None,
        }))
    }

    /// Run read-only `git --no-optional-locks status --porcelain` with `extra_args`.
    ///
    /// Always passes `--no-optional-locks` so read-only queries never contend
    /// on `index.lock` or fail trying to save a refreshed index on a full disk
    /// or read-only `.git` directory. Includes untracked nested worktrees; use
    /// `Self::status_porcelain_without_nested` when they should be excluded.
    pub fn status_porcelain_raw(&self, extra_args: &[&str]) -> anyhow::Result<Vec<u8>> {
        let mut args = vec!["--no-optional-locks", "status", "--porcelain"];
        args.extend_from_slice(extra_args);
        self.run_command_bytes(&args)
    }

    /// [`Self::status_porcelain_raw`] excluding untracked nested worktrees.
    ///
    /// Only probes registered worktrees when `git status` reports an untracked
    /// directory (`?? .../`), keeping clean, modified, and file-only worktrees O(1).
    fn status_porcelain_without_nested(&self, extra_args: &[&str]) -> anyhow::Result<Vec<u8>> {
        let stdout = self.status_porcelain_raw(extra_args)?;
        if !status_lists_untracked_directory(&stdout) {
            return Ok(stdout);
        }
        let exclusions = self.nested_worktree_exclusions(false)?;
        if exclusions.is_empty() {
            return Ok(stdout);
        }
        let mut args = vec!["--no-optional-locks", "status", "--porcelain"];
        args.extend_from_slice(extra_args);
        args.push("--");
        self.run_command_with_pathspecs(&args, exclusions)
    }

    /// Run `git --no-optional-locks status --porcelain -z` for this worktree,
    /// without its untracked nested worktrees.
    ///
    /// Uncached: use [`Self::status_porcelain_cached_with`] when parallel
    /// read-only tasks can share one snapshot. An explicit `--untracked-files`
    /// flag overrides `status.showUntrackedFiles`, so untracked-only dirtiness
    /// is reported in either mode.
    pub fn status_porcelain_z(&self, untracked_files_all: bool) -> anyhow::Result<Vec<u8>> {
        let untracked = if untracked_files_all {
            "--untracked-files=all"
        } else {
            "--untracked-files=normal"
        };
        self.status_porcelain_without_nested(&["-z", untracked])
    }

    /// Return cached `git status --porcelain -z` bytes for this worktree,
    /// without its untracked nested worktrees.
    ///
    /// Keyed by worktree path in the shared `RepoCache`, so parallel tasks that
    /// each want porcelain (e.g., working-tree diff + conflict detection during
    /// `wt list`) share a single subprocess. Uses `--no-optional-locks` to avoid
    /// index-lock contention with the `git write-tree` run by
    /// the working-tree conflict task in parallel. An explicit
    /// `--untracked-files` flag overrides `status.showUntrackedFiles`, so
    /// untracked-only dirtiness is reported in either mode.
    ///
    /// Pass `untracked_files_all` only when the caller needs individual
    /// untracked files — the JSON list path, which stats each one for
    /// `modified_at`. Every other caller uses `--untracked-files=normal`:
    /// one record per untracked directory, which keeps the per-worktree
    /// cache (cloned on every hit) small on renders that never read mtimes.
    /// The two modes are cached under separate keys, so a `normal` entry can
    /// never be served to a caller that needs `all` (and vice versa).
    pub fn status_porcelain_cached_with(
        &self,
        untracked_files_all: bool,
    ) -> anyhow::Result<Vec<u8>> {
        match self
            .repo
            .cache
            .status_porcelain
            .entry((self.path.clone(), untracked_files_all))
        {
            Entry::Occupied(e) => Ok(e.get().clone()),
            Entry::Vacant(e) => {
                let stdout = self.status_porcelain_z(untracked_files_all)?;
                Ok(e.insert(stdout).clone())
            }
        }
    }

    /// [`Self::status_porcelain_cached_with`] with `--untracked-files=normal`:
    /// one record per untracked directory. The default for every caller that
    /// only needs to know whether (and how) the tree is dirty.
    pub fn status_porcelain_cached(&self) -> anyhow::Result<Vec<u8>> {
        self.status_porcelain_cached_with(false)
    }

    /// Check if the working tree has uncommitted changes.
    ///
    /// Note: This does NOT detect files hidden via `git update-index --assume-unchanged`
    /// or `--skip-worktree`. We intentionally skip that check because:
    /// 1. Detecting hidden files requires `git ls-files -v` which lists ALL tracked files
    /// 2. On large repos (70k+ files), this adds noticeable latency to every clean check
    /// 3. Users who use skip-worktree are power users who understand the implications
    /// 4. A warning wouldn't prevent data loss anyway — it's informational only
    ///
    /// Untracked files and dirty submodules are always included, regardless of
    /// the user's `status.showUntrackedFiles` or `submodule.<name>.ignore`
    /// display preferences. An untracked nested worktree is excluded; see
    /// [`Self::dirty_files`].
    pub fn is_dirty(&self) -> anyhow::Result<bool> {
        Ok(!self.dirty_files()?.is_empty())
    }

    /// Return the raw `git status --porcelain` lines for uncommitted changes in
    /// this working tree (one entry per line, trailing newline stripped, in
    /// git's order). Returns an empty vec when clean. The same caveats as
    /// [`Self::is_dirty`] apply (skip-worktree files are invisible).
    ///
    /// Excludes untracked worktrees nested in this one, matching
    /// [`Self::is_dirty`], [`Self::ensure_clean`], and [`Self::stage`]. A
    /// caller about to remove the directory needs [`Self::files_lost_by_removal`]
    /// or [`Self::ensure_clean_for_removal`] instead.
    pub fn dirty_files(&self) -> anyhow::Result<Vec<String>> {
        let stdout = self.status_porcelain_without_nested(&[
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ])?;
        Ok(status_lines(&stdout))
    }

    /// [`Self::dirty_files`] including any untracked worktree nested in this
    /// one, which would be deleted along with the directory on removal.
    pub fn files_lost_by_removal(&self) -> anyhow::Result<Vec<String>> {
        let stdout =
            self.status_porcelain_raw(&["--untracked-files=normal", "--ignore-submodules=none"])?;
        Ok(status_lines(&stdout))
    }

    /// Get the root directory of this worktree (top-level of the working tree).
    ///
    /// Returns the canonicalized absolute path to the top-level directory.
    /// This could be the main worktree or a linked worktree. When the path is
    /// outside any work tree (bare repo root, non-repo directory, deleted
    /// CWD), falls back to `self.path` so callers (alias template expansion,
    /// hook context building) can degrade gracefully rather than aborting.
    ///
    /// Only confirmed toplevels are cached — the fallback path is returned
    /// but not persisted. This keeps `WORKTREE_ROOTS.contains_key(path)` as a
    /// reliable "is inside a work tree" signal for [`Self::prewarm_info`]'s
    /// short-circuit.
    pub fn root(&self) -> anyhow::Result<PathBuf> {
        match super::WORKTREE_ROOTS.entry(self.path.clone()) {
            Entry::Occupied(e) => Ok(e.get().clone()),
            Entry::Vacant(e) => match self
                .run_command_bytes(&["rev-parse", "--show-toplevel"])
                .ok()
                .and_then(|bytes| super::super::git_path_from_output(&bytes).ok())
                .and_then(|p| canonicalize(&p).ok())
            {
                Some(root) => Ok(e.insert(root).clone()),
                None => Ok(self.path.clone()),
            },
        }
    }

    /// Get the git directory (may be different from common-dir in worktrees).
    ///
    /// Always returns a canonicalized absolute path, resolving symlinks.
    /// This ensures consistent comparison with `git_common_dir()`.
    /// Result is cached process-wide in `GIT_DIRS` (keyed by worktree path).
    pub fn git_dir(&self) -> anyhow::Result<PathBuf> {
        match super::GIT_DIRS.entry(self.path.clone()) {
            Entry::Occupied(e) => Ok(e.get().clone()),
            Entry::Vacant(e) => {
                let stdout = self.run_command_bytes(&["rev-parse", "--git-dir"])?;
                Ok(e.insert(self.resolve_git_dir(&stdout)?).clone())
            }
        }
    }

    /// [`Self::git_dir`] for several worktrees, forking the uncached
    /// `git rev-parse --git-dir` lookups concurrently through
    /// [`Cmd::run_concurrently`]. Results are in input order.
    pub fn git_dirs(worktrees: &[WorkingTree<'_>]) -> Vec<anyhow::Result<PathBuf>> {
        const ARGS: [&str; 2] = ["rev-parse", "--git-dir"];
        let cached: Vec<Option<PathBuf>> = worktrees
            .iter()
            .map(|wt| super::GIT_DIRS.get(&wt.path).map(|e| e.value().clone()))
            .collect();
        let cmds: Vec<Cmd> = worktrees
            .iter()
            .zip(&cached)
            .filter(|(_, cached)| cached.is_none())
            .map(|(wt, _)| wt.git_command(&ARGS))
            .collect();
        let mut fetched = Cmd::run_concurrently(&cmds).into_iter();
        worktrees
            .iter()
            .zip(cached)
            .map(|(wt, cached)| {
                if let Some(git_dir) = cached {
                    return Ok(git_dir);
                }
                let output = fetched
                    .next()
                    .context("run_concurrently returned fewer results than commands")??;
                if !output.status.success() {
                    return Err(CommandError::from_failed_output("git", &ARGS, &output).into());
                }
                let git_dir = wt.resolve_git_dir(&output.stdout)?;
                Ok(super::GIT_DIRS
                    .entry(wt.path.clone())
                    .or_insert(git_dir)
                    .clone())
            })
            .collect()
    }

    /// Canonicalize `git rev-parse --git-dir` output run in this worktree.
    fn resolve_git_dir(&self, stdout: &[u8]) -> anyhow::Result<PathBuf> {
        let path = super::super::git_path_from_output(stdout)?;

        // Always canonicalize to resolve symlinks (e.g., /var -> /private/var on macOS)
        let absolute_path = if path.is_relative() {
            self.path.join(&path)
        } else {
            path
        };
        canonicalize(&absolute_path).context("Failed to resolve git directory")
    }

    /// Reason recorded by `git worktree lock`, if this worktree is locked.
    ///
    /// Reads the `locked` file in the worktree's git dir — the same file git
    /// writes and `git worktree list --porcelain` reports. Goes to the file
    /// rather than `list_worktrees()`, whose `RepoCache` entry planning may
    /// already have warmed with a stale lock state.
    ///
    /// `Ok(None)` — not locked. `Ok(Some(None))` — locked with no reason.
    /// `Ok(Some(Some(reason)))` — locked with a reason.
    pub fn lock_reason(&self) -> anyhow::Result<Option<Option<String>>> {
        let lock_path = self.git_dir()?.join("locked");
        match std::fs::read_to_string(&lock_path) {
            Ok(contents) => {
                let trimmed = contents.trim();
                Ok(Some(if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).context("Failed to read worktree lock"),
        }
    }

    /// The git operation this worktree is partway through, if any, read from
    /// the state files git writes under its git dir in the order
    /// [`git status`](https://git-scm.com/docs/git-status) consults them.
    pub fn operation_in_progress(&self) -> anyhow::Result<Option<InProgressOperation>> {
        Ok(operation_in_progress_at(&self.git_dir()?))
    }

    /// Paths the index still records as unmerged.
    ///
    /// A conflict git could not resolve leaves the path at stages 1–3 of the
    /// index, which is what makes `git commit` refuse. Reading the index
    /// rather than the state files answers a different question from
    /// [`operation_in_progress`](Self::operation_in_progress): a conflicted
    /// `git stash pop` leaves unmerged paths behind with no operation open at
    /// all.
    pub fn unmerged_paths(&self) -> anyhow::Result<Vec<String>> {
        let output = self
            .run_command(&PlumbingDiff::Files.args(&["--name-only", "--diff-filter=U", "-z"]))
            .context("Failed to list unmerged paths")?;
        Ok(output
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Fail when the index still holds unresolved conflicts.
    ///
    /// A precondition for the commands that stage on the user's behalf
    /// (`wt step commit`, `wt step squash`, `wt merge`,
    /// `wt step relocate --commit`). `git add -A` collapses
    /// an unmerged path's three stages into one entry, so it resolves the
    /// conflict as far as the index is concerned while the file on disk still
    /// holds `<<<<<<<` markers — and it takes git's own refusal to commit
    /// with it. Asking before staging is what keeps the markers out of a
    /// commit.
    ///
    /// `action` names the command the user typed. An entry point knows only
    /// that, and often not yet whether it will commit at all —
    /// `wt merge --no-commit` resolves its flags after this gate — so it
    /// refuses in the name of the operation it was asked for.
    ///
    /// Every one of those gates refuses *early* — ahead of hooks, approval
    /// prompts, and the LLM call, none of which is worth running for a commit
    /// that cannot happen. The staging itself is guarded by
    /// [`stage`](Self::stage), which runs the same check with nothing between
    /// it and the `git add`.
    pub fn ensure_no_unmerged_paths(&self, action: &str) -> anyhow::Result<()> {
        let files = self.unmerged_paths()?;
        if files.is_empty() {
            return Ok(());
        }
        Err(crate::git::GitError::UnmergedPaths {
            action: action.to_string(),
            files,
        }
        .into())
    }

    /// Stage the working tree on the user's behalf, refusing an unmerged index.
    ///
    /// **The only path to `git add` against a worktree's real index** — the
    /// other `git add` calls all write a throwaway index via
    /// [`temp_index`](Self::temp_index), which commits nothing. Staging
    /// for the user is what turns an unresolved conflict into a commit full of
    /// `<<<<<<<` markers (see
    /// [`ensure_no_unmerged_paths`](Self::ensure_no_unmerged_paths)), so the
    /// check and the `git add` live in one call rather than as a convention
    /// every caller re-applies. A command that stages through here cannot
    /// forget the gate, and cannot order it after the staging that destroys
    /// the evidence — `git add` collapses the index stages, so a check run
    /// afterwards passes vacuously.
    ///
    /// This is *in addition to* the callers' early refusals, not a replacement
    /// for them: the two guard different windows. `wt step commit` gates
    /// before its `pre-commit` hooks so a doomed commit runs no project
    /// commands — and those hooks are arbitrary project code, free to leave
    /// unmerged paths behind after that gate has passed.
    ///
    /// The refusal names the commit rather than taking an `action` from the
    /// caller, because the commit is the only thing this gate guards — staging
    /// on the user's behalf happens for no other reason. So
    /// `wt merge --no-squash` reports `Cannot commit` even though the user
    /// typed `merge`: that is the step actually blocked, and by then the flags
    /// have resolved and the commit is certain.
    ///
    /// [`StageMode::None`] stages nothing but is still gated: the caller is
    /// about to commit whatever the index already holds.
    ///
    /// [`StageMode::None`]: crate::config::StageMode::None
    pub fn stage(&self, mode: crate::config::StageMode) -> anyhow::Result<()> {
        self.ensure_no_unmerged_paths("commit")?;
        if let Some(args) = mode.add_args() {
            let exclusions = self.stage_exclusions(mode)?;
            if exclusions.is_empty() {
                self.run_command_bytes(args)
                    .context("Failed to stage changes")?;
            } else {
                let mut full = args.to_vec();
                full.push("--");
                self.run_command_with_pathspecs(&full, exclusions)
                    .context("Failed to stage changes")?;
            }
        }
        Ok(())
    }

    /// Pathspec exclusions for `mode`: only [`crate::config::StageMode::All`] can stage
    /// untracked nested worktrees. [`crate::config::StageMode::Tracked`] (`git add -u`) never
    /// touches untracked paths and exits 128 on an empty index if given
    /// pathspecs.
    fn stage_exclusions(&self, mode: crate::config::StageMode) -> anyhow::Result<Vec<String>> {
        if mode == crate::config::StageMode::All {
            self.nested_worktree_exclusions(true)
        } else {
            Ok(Vec::new())
        }
    }

    /// The repository's other worktrees that git lists as untracked in this one,
    /// as paths from its root. Reads on-disk registrations afresh so a worktree
    /// added by an earlier hook in the same command is visible immediately.
    pub fn untracked_nested_worktrees(&self) -> anyhow::Result<Vec<String>> {
        self.untracked_nested_worktrees_in(true)
    }

    fn untracked_nested_worktrees_in(&self, fresh: bool) -> anyhow::Result<Vec<String>> {
        let root = canonicalize(self.root()?).with_context(|| {
            format!("Failed to resolve {}", format_path_for_display(self.path()))
        })?;
        let nested: Vec<String> = self
            .repo
            .registered_worktrees_in(&root, fresh)?
            .into_iter()
            // Git doesn't look inside a repository on the way, whether another
            // nested worktree or a submodule, and refuses a pathspec in one.
            .filter(|nested| {
                !nested
                    .ancestors()
                    .skip(1)
                    .take_while(|dir| *dir != root)
                    .any(|dir| dir.join(".git").exists())
            })
            .filter_map(|nested| {
                let nested = nested.strip_prefix(&root).ok()?;
                Some(format!(":(top,literal){}", nested.to_slash_lossy()))
            })
            .collect();
        if nested.is_empty() {
            return Ok(Vec::new());
        }
        let args = [
            "ls-files",
            "--others",
            "--exclude-standard",
            "--full-name",
            "-z",
            "--",
        ];
        let stdout = self.run_command_with_pathspecs(&args, nested)?;
        Ok(String::from_utf8_lossy(&stdout)
            .split_terminator('\0')
            // Only a repository is listed as a directory. Files at a path whose
            // worktree is gone are listed one by one, and are changes.
            .filter_map(|path| path.strip_suffix('/').map(str::to_owned))
            .collect())
    }

    /// Pathspecs excluding [`Self::untracked_nested_worktrees`], for a command
    /// that also names what to include. Git refuses to add when an exclusion
    /// names an ignored path, so an ignored worktree must not be among them.
    pub(super) fn nested_worktree_exclusions(&self, fresh: bool) -> anyhow::Result<Vec<String>> {
        Ok(self
            .untracked_nested_worktrees_in(fresh)?
            .into_iter()
            .map(|nested| format!(":(top,exclude,literal){nested}"))
            .collect())
    }

    /// [`Self::run_command_bytes`] for `args` followed by magic pathspecs, which
    /// an inherited `GIT_LITERAL_PATHSPECS` would disable.
    fn run_command_with_pathspecs(
        &self,
        args: &[&str],
        pathspecs: Vec<String>,
    ) -> anyhow::Result<Vec<u8>> {
        let args: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string())
            .chain(pathspecs)
            .collect();
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let command = self
            .git_command(&arg_refs)
            .env_remove("GIT_LITERAL_PATHSPECS");
        Ok(run_checked(command, &args)?.stdout)
    }

    /// Check if this is a linked worktree (vs the main worktree).
    ///
    /// Returns `true` for linked worktrees (created via `git worktree add`),
    /// `false` for the main worktree (original clone location).
    ///
    /// Implementation: compares `git_dir` vs `common_dir`. In linked worktrees,
    /// the `.git` file points to `.git/worktrees/NAME`, so they differ. In the
    /// main worktree, both point to the same `.git` directory.
    ///
    /// For bare repos, all worktrees are "linked" (returns `true`).
    pub fn is_linked(&self) -> anyhow::Result<bool> {
        let git_dir = self.git_dir()?;
        let common_dir = self.repo.git_common_dir();
        Ok(git_dir != common_dir)
    }

    /// Refuse when the directory at this worktree's path does not hold this
    /// worktree.
    ///
    /// Git makes this check itself before `git worktree remove` and refuses
    /// with `validation failed … does not point back to
    /// '.git/worktrees/<id>'`, `--force` included. Worktrunk's removal fast
    /// path renames the directory into trash rather than asking git to (see
    /// [`stage_worktree_removal`](crate::git::remove::stage_worktree_removal)),
    /// so git's validation never runs and the guarantee has to be made here.
    /// Removing the wrong directory is unrecoverable, whether it holds a full
    /// clone that came to sit at a stale registration's path (uncommitted work
    /// and, for a repo never pushed, the only copy of its objects) or a sibling
    /// worktree of this repository, moved onto the path after this one was
    /// deleted.
    ///
    /// So the test is git's own: the directory's `.git` must name *this
    /// registration*, and that registration's `gitdir` file must name this
    /// directory back (`registration_worktree_path`). Repository-level
    /// ownership is the weaker half: a sibling worktree's git dir sits under
    /// `<common>/worktrees/` too, so asking only which repository the occupant
    /// answers to accepts one moved onto this path. The main worktree is the
    /// same test where there is no registration to point back at: its git dir
    /// *is* the common dir, and that equality is the whole of it.
    ///
    /// Resolution reads the `.git` entry in this directory on every call
    /// (`Repository::git_dir_at`) instead of going through the `GIT_DIRS`-cached
    /// [`git_dir`](Self::git_dir), which would answer from whenever an earlier
    /// caller asked. That is what makes the second call worth making: removal
    /// gates at planning and again at the rename, with the approval prompt and
    /// the `pre-remove` hook running in between.
    ///
    /// Deliberately not a `prunable` check — git leaves the registration alone
    /// precisely because the occupant's own `.git` resolves, so
    /// [`Repository::usable_worktree_for_branch`] sees nothing wrong here. The
    /// two cover different halves of "the directory no longer holds this
    /// worktree": prunable is the half git notices, this is the half it does
    /// not.
    ///
    /// Returns the git dir that answers for this worktree: the common dir for
    /// the main worktree, its registration under `<common>/worktrees/`
    /// otherwise.
    pub fn ensure_holds_this_worktree(&self) -> anyhow::Result<PathBuf> {
        let common_dir = self.repo.git_common_dir();
        // A git dir that can't be resolved at all is the strongest form of "not
        // this worktree": nothing there answers for it. Treating that as a
        // refusal keeps the failure closed.
        let git_dir = Repository::git_dir_at(&self.path);
        if git_dir.as_deref() == Some(common_dir) {
            return Ok(common_dir.to_path_buf());
        }

        let occupant_registered_at = git_dir
            .as_deref()
            .and_then(|dir| self.repo.registered_path(dir));
        if let Some(registration) = git_dir
            && occupant_registered_at
                .as_deref()
                .is_some_and(|recorded| paths_match(recorded, &self.path))
        {
            return Ok(registration);
        }

        Err(GitError::WorktreePathNotOurs {
            path: self.path.clone(),
            occupant_registered_at,
        }
        .into())
    }

    /// Ensure this worktree has no uncommitted changes, for an action that
    /// leaves its directory (and any untracked worktree nested in it) in place.
    ///
    /// Matches [`Self::is_dirty`] and [`Self::dirty_files`]. A caller about to
    /// remove the directory needs [`Self::ensure_clean_for_removal`] instead.
    ///
    /// - `action` describes what was blocked (e.g., "promote").
    /// - `branch` identifies which branch for multi-worktree operations.
    /// - `force_hint` when true, the error hint mentions `--force` as an alternative.
    pub fn ensure_clean(
        &self,
        action: &str,
        branch: Option<&str>,
        force_hint: bool,
    ) -> anyhow::Result<()> {
        refuse_dirty(self.dirty_files()?, action, branch, force_hint)
    }

    /// Ensure this worktree is clean before removing its directory: no
    /// uncommitted changes, and no untracked worktree nested in it.
    ///
    /// Matches [`Self::files_lost_by_removal`].
    pub fn ensure_clean_for_removal(
        &self,
        action: &str,
        branch: Option<&str>,
        force_hint: bool,
    ) -> anyhow::Result<()> {
        refuse_dirty(self.files_lost_by_removal()?, action, branch, force_hint)
    }

    /// Get line diff statistics for working tree changes (unstaged + staged).
    pub fn working_tree_diff_stats(&self) -> anyhow::Result<LineDiff> {
        let stdout = self.run_command(&PlumbingDiff::Index.args(&[
            "--shortstat",
            "--find-renames",
            "HEAD",
            "--",
        ]))?;
        Ok(LineDiff::from_shortstat(&stdout))
    }

    /// Working-tree diff stats vs HEAD that also count untracked files.
    /// The scope matches `wt step diff`. Plumbing ignores the user's diff
    /// configuration, and explicit rename detection pairs moves.
    ///
    /// Untracked paths enter a temporary index as intent-to-add entries, which
    /// lets one diff pair them with tracked deletions as renames without writing
    /// their contents as blobs.
    pub fn working_tree_diff_stats_with_untracked(&self) -> anyhow::Result<LineDiff> {
        let idx = self.temp_index_with_untracked()?;
        let stdout = idx.run_command(PlumbingDiff::Index.args(&[
            "--shortstat",
            "--find-renames",
            "--end-of-options",
            "HEAD",
            "--",
        ]))?;
        Ok(LineDiff::from_shortstat(&stdout))
    }

    /// Open a working copy of this worktree's index for staging
    /// operations that must not mutate the real index. See
    /// [`TempIndex`] for the rationale and call sites.
    pub fn temp_index(&self) -> anyhow::Result<TempIndex> {
        let git_dir = self.git_dir()?;
        let worktree_root = self.root()?;
        let real_index = git_dir.join("index");
        let log_ctx = path_to_logging_context(self.path());

        // A private directory owns the index and Git's replacement `.lock`.
        // Its stable owner lock protects both across Git's atomic renames,
        // including a command suspended beyond the cleanup retention period.
        let directory = OwnedTempDir::create(TempDirKind::Index, &git_dir)?;
        let temp = directory.path().join("index");
        let mut real_index_file = match std::fs::File::open(&real_index) {
            Ok(file) => Some(file),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("Failed to open index file"),
        };
        if let Some(real_index_file) = &mut real_index_file {
            let mut temp_file =
                std::fs::File::create_new(&temp).context("Failed to create temporary index")?;
            std::io::copy(real_index_file, &mut temp_file).context("Failed to copy index file")?;
            // Git trusts the stat data of a file older than the index. Keep the
            // index's own mtime, or git would trust an edit made in the same
            // clock tick as the index and miss it.
            real_index_file
                .metadata()
                .and_then(|metadata| temp_file.set_modified(metadata.modified()?))
                .context("Failed to copy index file times")?;
        }
        // No real index means an empty index; let Git create it when needed.

        Ok(TempIndex {
            temp,
            _directory: directory,
            worktree_root,
            log_ctx,
            object_store_environment: self.repo.object_store_environment().map(
                |(directory, alternates)| (directory.to_path_buf(), alternates.to_os_string()),
            ),
        })
    }

    /// A temporary copy of this worktree's index, with the paths `mode` selects
    /// staged as [`Self::stage`] would, minus its unmerged-paths gate.
    pub fn staged_temp_index(&self, mode: crate::config::StageMode) -> anyhow::Result<TempIndex> {
        let index = self.temp_index()?;
        index.stage(mode, self.stage_exclusions(mode)?)?;
        Ok(index)
    }

    /// Write a tree containing the index plus tracked working-tree changes.
    ///
    /// A temporary index keeps the user's staging state unchanged. The conflict
    /// probe is advisory and leaves untracked paths out of its synthetic tree.
    pub fn write_tracked_worktree_tree(&self) -> anyhow::Result<String> {
        let index = self.temp_index()?;
        // With no pathspec, `add -u` also accepts an empty index (a staged
        // deletion of every tracked file, or a missing real index). The command
        // still covers the whole worktree because TempIndex runs at its root.
        index.run_command(["add".to_string(), "-u".to_string(), "--sparse".to_string()])?;
        index.write_tree()
    }

    /// Write a tree containing the current index state without changing the
    /// real index. Copying the index keeps a missing real index absent while
    /// avoiding a working-tree scan for staged-only changes.
    pub fn write_index_tree(&self) -> anyhow::Result<String> {
        self.temp_index()?.write_tree()
    }

    /// Determine whether there are staged changes in the index.
    ///
    /// Returns `Ok(true)` when staged changes are present, `Ok(false)` otherwise.
    ///
    /// Note: The index is per-worktree in git, so this checks this specific
    /// worktree's staging area.
    ///
    /// Plumbing ignores user diff display configuration. Intent-to-add entries
    /// remain invisible here, matching porcelain `git diff --cached`.
    pub fn has_staged_changes(&self) -> anyhow::Result<bool> {
        let base = self.index_base()?;
        let args = PlumbingDiff::Index.args(&[
            "--cached",
            "--ita-invisible-in-index",
            "--quiet",
            "--end-of-options",
            &base,
        ]);
        let output = self.run_command_output(&args)?;
        match output.status.code() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(CommandError::from_failed_output("git", &args, &output).into()),
        }
    }

    /// Determine whether staging with `mode` would leave content to commit.
    ///
    /// Staging modes are evaluated against a temporary index so staged and
    /// unstaged changes combine exactly as `git add` would, without modifying
    /// the user's index.
    pub fn has_committable_changes(&self, mode: crate::config::StageMode) -> anyhow::Result<bool> {
        match mode {
            crate::config::StageMode::None => self.has_staged_changes(),
            crate::config::StageMode::All | crate::config::StageMode::Tracked => {
                let base = self.index_base()?;
                self.staged_temp_index(mode)?.has_staged_changes(&base)
            }
        }
    }

    /// Paths (relative to the worktree root) of `160000` gitlink entries in the
    /// index whose directory on disk is non-empty — whether or not `.gitmodules`
    /// maps them.
    ///
    /// Runs from the worktree root without a magic pathspec (so
    /// `GIT_LITERAL_PATHSPECS=1` cannot hide gitlinks), decodes raw bytes via
    /// `git_path_from_bytes`, and fails closed on unreadable directories.
    pub fn populated_gitlinks(&self) -> anyhow::Result<Vec<PathBuf>> {
        let root = self.root()?;
        let stdout = self.repo.worktree_at(&root).run_command_bytes(&[
            "ls-files",
            "--stage",
            "--full-name",
            "-z",
        ])?;
        let mut populated = Vec::new();
        for entry in stdout.split(|&b| b == 0).filter(|e| !e.is_empty()) {
            let Some(rest) = entry.strip_prefix(b"160000 ") else {
                continue;
            };
            let Some(tab) = rest.iter().position(|&b| b == b'\t') else {
                continue;
            };
            let rel = super::super::git_path_from_bytes(&rest[tab + 1..])
                .context("Failed to decode gitlink path")?;
            let dir = root.join(&rel);
            match std::fs::read_dir(&dir) {
                Ok(mut entries) => {
                    if entries.next().transpose()?.is_some() {
                        populated.push(rel);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "Failed to read gitlink directory {}",
                            format_path_for_display(&dir)
                        )
                    });
                }
            }
        }
        Ok(populated)
    }

    /// Whether git's own submodule gate (`git worktree remove` without `--force`
    /// and `git worktree move`) treats this worktree as having submodules:
    /// either a `<git_dir>/modules` directory (which `git submodule deinit`
    /// leaves behind) or a populated gitlink.
    pub fn has_submodules(&self) -> anyhow::Result<bool> {
        if self.git_dir()?.join("modules").is_dir() {
            return Ok(true);
        }
        Ok(!self.populated_gitlinks()?.is_empty())
    }

    /// Submodules with modified or untracked files inside them, which
    /// [`Self::create_removal_backup`] cannot capture (a parent tree records
    /// only the submodule commit OID).
    ///
    /// Pre-checks [`Self::populated_gitlinks`] so zero-submodule repos pay no
    /// extra `git status` call under `--force`.
    pub(crate) fn submodules_with_uncommitted_changes(&self) -> anyhow::Result<Vec<String>> {
        if self.populated_gitlinks()?.is_empty() {
            return Ok(Vec::new());
        }
        let stdout = self.run_command_bytes(&[
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "-z",
            "--no-renames",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ])?;
        let text = String::from_utf8_lossy(&stdout);
        let mut dirty = Vec::new();
        for record in text.split('\0').filter(|r| !r.is_empty()) {
            let field_count = if record.starts_with("1 ") {
                9
            } else if record.starts_with("u ") {
                11
            } else {
                continue;
            };
            let mut fields = record.splitn(field_count, ' ');
            let _kind = fields.next();
            let _xy = fields.next();
            if let Some(sub) = fields.next()
                && sub.starts_with('S')
                && sub.contains(['M', 'U'])
                && let Some(path) = fields.last()
            {
                dirty.push(path.to_string());
            }
        }
        Ok(dirty)
    }

    /// Initialized submodules, recursively, holding commits that no
    /// remote-tracking ref reaches, by display path. Reflog-only commits
    /// count: removing the worktree deletes a module store along with them.
    /// A shallow or SHA-fetched pin can report commits a remote does hold.
    ///
    /// Pre-checks [`Self::populated_gitlinks`] so repos without populated
    /// submodules (including empty unmapped gitlinks) avoid spawning the
    /// `git submodule` shell script.
    pub fn submodules_with_local_commits(&self) -> anyhow::Result<Vec<String>> {
        if self.populated_gitlinks()?.is_empty() {
            return Ok(Vec::new());
        }
        let output = self.run_command(&[
            "submodule",
            "foreach",
            "--quiet",
            "--recursive",
            r#"test -z "$(git rev-list --all --reflog --not --remotes --max-count=1)" || echo "$displaypath""#,
        ])?;
        Ok(output.lines().map(String::from).collect())
    }

    /// Back up the index, as a squash is about to commit it, to `refs/wt-backup/<branch>`.
    ///
    /// Writes the index as a commit whose parent is `HEAD`, so one commit holds
    /// both the branch tip being rewritten and the changes the squash sweeps in,
    /// and records it in the ref's reflog. Unstaged and untracked files are not
    /// captured; the squash leaves them in place. The index, the working tree and
    /// the stash list are untouched.
    ///
    /// Plumbing throughout, so no config hides part of the index: `git stash
    /// create` honors `submodule.<name>.ignore=all` and sees nothing in a staged
    /// gitlink bump. The backup commit is never signed.
    ///
    /// To recover, `git reflog show <ref>` lists the backups;
    /// `git read-tree <sha>` restores that index, `git checkout <sha> -- .` also
    /// restores the files, and `<sha>^` is the branch tip before the squash.
    ///
    /// Returns the backup commit's SHA and the ref retaining it.
    ///
    /// # Example
    /// ```no_run
    /// use worktrunk::git::Repository;
    ///
    /// let repo = Repository::current()?;
    /// let wt = repo.current_worktree();
    /// let backup = wt.create_safety_backup("feature → main (squash)")?;
    /// println!("Backup created: {}", backup.sha);
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn create_safety_backup(&self, message: &str) -> anyhow::Result<SafetyBackup> {
        let tree = self.run_command(&["write-tree"])?;
        self.record_backup(tree.trim(), Some("HEAD"), message)
    }

    /// Back up every uncommitted change, as `wt remove --force` is about to
    /// discard the worktree, to `refs/wt-backup/<branch>`.
    ///
    /// Like [`Self::create_safety_backup`], but the snapshot is what `git add
    /// -A` would stage — staged, unstaged and untracked files — written through
    /// a [`TempIndex`] so the real index is untouched. Ignored files and changes
    /// inside submodules are not captured, and of an untracked nested worktree
    /// only the commit it is at. The parent is `HEAD`, or none on an unborn
    /// branch, so the backup also retains the branch tip after the branch is
    /// deleted.
    pub fn create_removal_backup(&self, message: &str) -> anyhow::Result<SafetyBackup> {
        let index = self.temp_index()?;
        index.stage(crate::config::StageMode::All, Vec::new())?;
        let tree = index.write_tree()?;
        let parent = self.head_sha()?;
        self.record_backup(&tree, parent.as_deref(), message)
    }

    /// Commit `tree` with `parent` and record it in the reflog of
    /// `refs/wt-backup/<branch>`.
    fn record_backup(
        &self,
        tree: &str,
        parent: Option<&str>,
        message: &str,
    ) -> anyhow::Result<SafetyBackup> {
        let mut args = vec!["commit-tree", "--no-gpg-sign", tree];
        if let Some(parent) = parent {
            args.extend(["-p", parent]);
        }
        args.extend(["-m", message]);
        let backup_sha = self
            .run_command(&args)
            .context("Failed to create backup commit")?
            .trim()
            .to_string();
        self.record_backup_ref(backup_sha, message, None)
    }

    /// Point `refs/wt-backup/<branch>` (or `refs/wt-backup/<branch>-<suffix>`
    /// when `suffix` keeps multiple backups from one removal on distinct refs)
    /// at `backup_sha`, with a reflog entry.
    pub(crate) fn record_backup_ref(
        &self,
        backup_sha: String,
        message: &str,
        suffix: Option<&str>,
    ) -> anyhow::Result<SafetyBackup> {
        // Read fresh rather than through the cached `branch()`: HEAD can have
        // moved since it was cached. Detached HEAD backs up to
        // `refs/wt-backup/HEAD`.
        let branch = self.read_branch().unwrap_or_else(|| "HEAD".to_string());
        let label = match suffix {
            Some(suffix) => format!("{branch}-{suffix}"),
            None => branch,
        };

        // Slashes are valid in ref names, so use the branch as-is —
        // flattening `/` to `-` would collide e.g. `a/b` with `a-b`.
        // --create-reflog creates the reflog without adding to the stash list.
        let mut ref_name = format!("refs/wt-backup/{label}");
        let record = |ref_name: &str| {
            self.run_command(&[
                "update-ref",
                "--create-reflog",
                "-m",
                message,
                ref_name,
                &backup_sha,
            ])
        };
        if let Err(error) = record(&ref_name) {
            #[cfg(unix)]
            crate::signal_forwarder::check_cancelled()?;
            // Git can't hold both `feature` and `feature/login`, and an old
            // backup outlives its branch. A name with no `/` avoids that.
            ref_name = format!("refs/wt-backup/{}+", label.replace('/', "+"));
            if record(&ref_name).is_err() {
                return Err(error.context("Failed to create backup ref"));
            }
        }

        Ok(SafetyBackup {
            sha: backup_sha,
            ref_name,
        })
    }
}

/// A temporary copy of a worktree's index, plus the bits needed to run
/// `git` commands against it.
///
/// Built by [`WorkingTree::temp_index`]. Drop deletes its private directory.
///
/// Some operations need to "stage something" — register untracked files,
/// or `git add -A` everything — to feed a follow-up `git diff` /
/// `git write-tree` / `git diff --shortstat`. Doing that against the real
/// index would mutate the user's staging state. The trick is to copy the
/// real index, point `GIT_INDEX_FILE` at the copy, and run those
/// operations there. For example,
/// [`WorkingTree::working_tree_diff_stats_with_untracked`] (@± with untracked,
/// used by list and statusline) and the `--dry-run` previews of `wt step
/// commit` and `wt step squash` (mirror the `--stage` mode without changing
/// the user's index) build one; the callers of [`WorkingTree::temp_index`] are
/// the full list.
pub struct TempIndex {
    temp: PathBuf,
    /// Removes the index's directory on drop.
    _directory: OwnedTempDir,
    worktree_root: PathBuf,
    log_ctx: String,
    /// Copied from the [`Repository`] so a redirected `wt list` writes the temp
    /// index's `write-tree` objects into the temporary store. `None` on the
    /// normal persistent path. See [`Repository::redirect_objects_for_observation`].
    object_store_environment: Option<(PathBuf, OsString)>,
}

impl TempIndex {
    /// Path to the temporary index file.
    pub fn path(&self) -> &Path {
        &self.temp
    }

    /// Stage the paths selected by `mode` into this temporary index, leaving
    /// out `exclusions`.
    fn stage(&self, mode: crate::config::StageMode, exclusions: Vec<String>) -> anyhow::Result<()> {
        let Some(add_args) = mode.add_args() else {
            return Ok(());
        };
        let mut args: Vec<String> = add_args.iter().map(|arg| (*arg).to_string()).collect();
        if !exclusions.is_empty() {
            args.push("--".to_string());
            args.extend(exclusions);
        }
        // A user's exported literal setting would disable any exclusions.
        let command = self
            .command(args.iter().cloned())
            .env_remove("GIT_LITERAL_PATHSPECS");
        run_checked(command, &args)?;
        Ok(())
    }

    /// Write the temporary index as a tree and return its object id.
    fn write_tree(&self) -> anyhow::Result<String> {
        self.run_command(["write-tree"])
            .map(|output| output.trim().to_string())
    }

    fn has_staged_changes(&self, base: &str) -> anyhow::Result<bool> {
        let args = PlumbingDiff::Index.args(&[
            "--cached",
            "--ita-invisible-in-index",
            "--quiet",
            "--end-of-options",
            base,
        ]);
        let output = self
            .command(args.iter().copied())
            .run()
            .with_context(|| format!("Failed to execute: git {}", args.join(" ")))?;
        match output.status.code() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(CommandError::from_failed_output("git", &args, &output).into()),
        }
    }

    /// Register untracked files in the temporary index without adding their
    /// contents. A following `git diff <base>` can then include those files as
    /// new while preserving the user's real index and staging state.
    ///
    /// [`pathspecs_without_temp_dirs`] leaves out other commands' temporary
    /// directories when the system temp directory is inside the worktree.
    /// `exclusions` are further pathspecs to leave out.
    pub(super) fn register_untracked(&self, exclusions: Vec<String>) -> anyhow::Result<()> {
        let args: Vec<String> = [
            "add",
            "--intent-to-add",
            // An untracked file may sit outside a sparse-checkout definition.
            // Without --sparse git refuses the entire add, hiding both that
            // file and otherwise-valid worktree changes from the preview.
            "--sparse",
            "--",
        ]
        .map(String::from)
        .into_iter()
        .chain(pathspecs_without_temp_dirs())
        .chain(exclusions)
        .collect();
        // A user's exported literal setting would disable the exclusions.
        let command = self
            .command(args.iter().cloned())
            .env_remove("GIT_LITERAL_PATHSPECS");
        run_checked(command, &args)?;
        Ok(())
    }

    fn run_command(
        &self,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> anyhow::Result<String> {
        let output = self.run_command_output(args)?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn run_command_output(
        &self,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> anyhow::Result<std::process::Output> {
        let args: Vec<String> = args.into_iter().map(Into::into).collect();
        run_checked(self.command(args.iter().cloned()), &args)
    }

    /// Build a `git` command pointed at this temp index.
    ///
    /// Wires `current_dir` to the worktree root, the worktree's logging
    /// context, and `GIT_INDEX_FILE`. The caller adds the subcommand and
    /// chooses `.run()` / `.stream()`.
    ///
    /// Scrubs the inherited git-discovery vars for the same reason
    /// [`WorkingTree::run_command_output`] does, then sets its own
    /// `GIT_INDEX_FILE` (and, for a redirected repository, its own object-store
    /// vars) after the scrub — `Cmd` applies env mutations in call order, so
    /// those sets survive it.
    pub(super) fn command<I, S>(&self, args: I) -> Cmd
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let command = Cmd::new("git")
            .args(args)
            .current_dir(&self.worktree_root)
            .context(self.log_ctx.clone())
            .scrub_git_discovery_env()
            .env("GIT_INDEX_FILE", self.path());
        match &self.object_store_environment {
            Some((directory, alternates)) => command
                .env("GIT_OBJECT_DIRECTORY", directory)
                .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternates),
            None => command,
        }
    }
}

/// Run a `git` command built from `args`, turning a non-zero exit into an error.
fn run_checked(command: Cmd, args: &[String]) -> anyhow::Result<std::process::Output> {
    let output = command
        .run()
        .with_context(|| format!("Failed to execute: git {}", args.join(" ")))?;
    if !output.status.success() {
        return Err(CommandError::from_failed_output("git", args, &output).into());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use crate::git::{LineDiff, Repository};
    use crate::shell_exec::Cmd;
    use crate::testing::TestRepo;
    use std::path::Path;

    #[test]
    fn lock_reason_errors_when_locked_is_unreadable() {
        let mut test = TestRepo::with_initial_commit();
        let worktree_path = test.add_worktree("feature");
        let repo = Repository::at(test.root_path()).unwrap();
        let worktree = repo.worktree_at(&worktree_path);
        let lock_path = worktree.git_dir().unwrap().join("locked");
        std::fs::create_dir(&lock_path).unwrap();
        let err = worktree.lock_reason().unwrap_err();
        assert!(
            err.to_string().contains("Failed to read worktree lock"),
            "expected a lock-file IO error, got {err:?}"
        );
    }

    #[test]
    fn has_staged_changes_surfaces_git_errors() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        let worktree = repo.current_worktree();
        std::fs::write(worktree.git_dir().unwrap().join("index"), "not an index").unwrap();

        let error = worktree.has_staged_changes().unwrap_err();
        assert!(
            error.to_string().contains("git diff"),
            "expected the failed git command, got {error:#}"
        );
    }

    #[test]
    fn has_staged_changes_checks_whole_worktree_from_nested_discovery_path() {
        let test = TestRepo::with_initial_commit();
        let nested = test.root_path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(test.root_path().join("staged.txt"), "staged\n").unwrap();
        test.run_git(&["add", "staged.txt"]);
        test.run_git(&["config", "diff.relative", "true"]);

        let repo = Repository::at(&nested).unwrap();
        assert!(
            repo.current_worktree().has_staged_changes().unwrap(),
            "staged paths outside the discovery directory must remain visible"
        );
    }

    #[test]
    fn has_staged_changes_ignores_intent_to_add_entries() {
        let test = TestRepo::with_initial_commit();
        std::fs::write(test.root_path().join("intent.txt"), "unstaged\n").unwrap();
        test.run_git(&["add", "--intent-to-add", "intent.txt"]);

        let repo = Repository::at(test.root_path()).unwrap();
        assert!(
            !repo.current_worktree().has_staged_changes().unwrap(),
            "an intent-to-add entry has no staged content"
        );
    }

    #[test]
    fn has_staged_changes_sees_staged_gitlink_behind_submodule_ignore() {
        let test = TestRepo::with_initial_commit();
        std::fs::write(
            test.root_path().join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n",
        )
        .unwrap();
        test.run_git(&["add", ".gitmodules"]);
        test.run_git(&["commit", "-m", "register submodule"]);
        test.run_git(&["config", "submodule.sub.ignore", "all"]);
        let head = test.git_output(&["rev-parse", "HEAD"]);
        test.run_git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},sub"),
        ]);

        let repo = Repository::at(test.root_path()).unwrap();
        assert!(
            repo.current_worktree().has_staged_changes().unwrap(),
            "a staged gitlink must stay visible through submodule.<name>.ignore"
        );
    }

    #[test]
    fn has_committable_changes_matches_stage_modes_without_mutating_index() {
        let test = TestRepo::with_initial_commit();
        std::fs::write(test.root_path().join("tracked.txt"), "base\n").unwrap();
        test.run_git(&["add", "tracked.txt"]);
        test.run_git(&["commit", "-m", "add tracked file"]);
        std::fs::write(test.root_path().join("tracked.txt"), "changed\n").unwrap();
        std::fs::write(test.root_path().join("untracked.txt"), "new\n").unwrap();

        let repo = Repository::at(test.root_path()).unwrap();
        let worktree = repo.current_worktree();
        assert!(
            worktree
                .has_committable_changes(crate::config::StageMode::Tracked)
                .unwrap()
        );
        assert!(
            worktree
                .has_committable_changes(crate::config::StageMode::All)
                .unwrap()
        );
        assert!(
            !worktree
                .has_committable_changes(crate::config::StageMode::None)
                .unwrap(),
            "temporary staging must not modify the real index"
        );

        test.run_git(&["add", "tracked.txt"]);
        assert!(
            worktree
                .has_committable_changes(crate::config::StageMode::None)
                .unwrap()
        );
    }

    #[test]
    fn has_committable_changes_all_ignores_dirty_submodule_contents() {
        let test = TestRepo::with_initial_commit();
        let sub_source = test.root_path().parent().unwrap().join("sub-source");
        std::fs::create_dir_all(&sub_source).unwrap();
        test.run_git_in(&sub_source, &["init", "-b", "main"]);
        std::fs::write(sub_source.join("sub.txt"), "base\n").unwrap();
        test.run_git_in(&sub_source, &["add", "sub.txt"]);
        test.run_git_in(&sub_source, &["commit", "-m", "sub init"]);
        test.run_git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_source.to_str().unwrap(),
            "submod",
        ]);
        test.run_git(&["commit", "-m", "add submodule"]);
        std::fs::write(test.root_path().join("submod/sub.txt"), "dirty\n").unwrap();

        let repo = Repository::at(test.root_path()).unwrap();
        let worktree = repo.current_worktree();
        assert!(worktree.is_dirty().unwrap());
        assert!(
            !worktree
                .has_committable_changes(crate::config::StageMode::All)
                .unwrap(),
            "dirty submodule contents cannot be staged in the parent repository"
        );
    }

    #[test]
    fn prewarm_info_populates_every_field_on_a_branch() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(test.root_path());

        let info = wt.prewarm_info().unwrap();

        assert!(info.is_inside);
        assert_eq!(info.root.as_deref(), Some(wt.root().unwrap().as_path()));
        assert_eq!(
            info.git_dir.as_deref(),
            Some(wt.git_dir().unwrap().as_path())
        );
        assert_eq!(info.current_branch, Some(Some("main".to_string())));
    }

    #[test]
    fn head_sha_tracks_head_movement() {
        // `head_sha()` always reads fresh — a commit between calls must be
        // visible without invalidation. Guards against re-introducing a cache.
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(test.root_path());

        let before = wt.head_sha().unwrap().expect("HEAD resolved after init");

        std::fs::write(test.root_path().join("file.txt"), "second").unwrap();
        test.run_git(&["add", "."]);
        test.run_git(&["commit", "-m", "second"]);

        let after = wt
            .head_sha()
            .unwrap()
            .expect("HEAD still resolved after second commit");
        assert_ne!(before, after, "head_sha must reflect the new commit");
    }

    #[test]
    fn head_sha_ignores_a_file_named_head_on_an_unborn_branch() {
        let test = TestRepo::new();
        std::fs::write(test.root_path().join("HEAD"), "file").unwrap();
        let repo = Repository::at(test.root_path()).unwrap();

        assert_eq!(repo.current_worktree().head_sha().unwrap(), None);
    }

    #[test]
    fn cached_porcelain_reports_untracked_files_hidden_by_user_config() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&["config", "status.showUntrackedFiles", "no"]);
        std::fs::write(test.root_path().join("hidden-by-config.txt"), "loose\n").unwrap();

        let repo = Repository::at(test.root_path()).unwrap();
        let status = repo.current_worktree().status_porcelain_cached().unwrap();

        assert!(
            status
                .windows(b"?? hidden-by-config.txt".len())
                .any(|w| w == b"?? hidden-by-config.txt"),
            "the shared status snapshot must override status.showUntrackedFiles=no: {status:?}"
        );
    }

    #[test]
    fn clean_checks_report_untracked_files_hidden_by_user_config() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&["config", "status.showUntrackedFiles", "no"]);
        std::fs::write(test.root_path().join("hidden-by-config.txt"), "loose\n").unwrap();

        assert!(
            test.git_output(&["status", "--porcelain"]).is_empty(),
            "the fixture must demonstrate that the user setting hides the file"
        );

        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.current_worktree();

        assert!(
            wt.is_dirty().unwrap(),
            "clean checks must not inherit status.showUntrackedFiles"
        );
        assert_eq!(
            wt.dirty_files().unwrap(),
            vec!["?? hidden-by-config.txt"],
            "the destructive guard must name the hidden untracked file"
        );
    }

    #[test]
    fn prewarm_info_second_call_returns_cached_snapshot() {
        // Once `worktree_roots` is primed, subsequent `prewarm_info` calls
        // must reconstruct from the caches rather than spawning a second
        // `git rev-parse`. We verify by mutating the cache after the first
        // call — a subprocess run would overwrite via `or_insert_with`
        // (no-op on occupied), but the short-circuit just reads the cache,
        // so our sentinel value survives.
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(test.root_path());

        let first = wt.prewarm_info().unwrap();
        let sentinel_root = std::path::PathBuf::from("/nonexistent/sentinel");
        super::super::WORKTREE_ROOTS.insert(wt.path().to_path_buf(), sentinel_root.clone());

        let second = wt.prewarm_info().unwrap();
        assert_eq!(second.root.as_deref(), Some(sentinel_root.as_path()));
        assert_eq!(second.git_dir, first.git_dir);
        assert_eq!(second.current_branch, first.current_branch);
    }

    #[test]
    fn root_fallback_outside_work_tree_does_not_pollute_cache() {
        // Invariant: `WORKTREE_ROOTS.contains_key(path)` ⇔ `path` is inside a
        // work tree. `root()` still returns `self.path` as a fallback for
        // graceful degradation (bare-repo aliases, deleted-CWD recovery), but
        // that fallback must never be cached — otherwise `prewarm_info`'s
        // short-circuit would misreport `is_inside: true` on the next call.
        let tmp = crate::testing::tempdir().unwrap();
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(tmp.path());

        let fallback = wt.root().expect("root() returns fallback, never errors");
        assert_eq!(fallback, wt.path());
        assert!(
            !super::super::WORKTREE_ROOTS.contains_key(wt.path()),
            "fallback must not populate the cache"
        );

        let info = wt.prewarm_info().unwrap();
        assert!(!info.is_inside);
        assert!(info.root.is_none());
    }

    #[test]
    fn create_safety_backup_distinguishes_slash_and_dash_branches() {
        // Branches `a/b` and `a-b` must back up to distinct refs;
        // flattening `/` to `-` would let one backup clobber the other.
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(test.root_path());

        for branch in ["a/b", "a-b"] {
            test.run_git(&["switch", "-c", branch]);
            wt.create_safety_backup(&format!("{branch} (squash)"))
                .unwrap();
            test.run_git(&["switch", "main"]);
        }

        let refs = test.git_output(&["for-each-ref", "--format=%(refname)", "refs/wt-backup/"]);
        let mut listed: Vec<&str> = refs.lines().collect();
        listed.sort();
        assert_eq!(
            listed,
            vec!["refs/wt-backup/a-b", "refs/wt-backup/a/b"],
            "expected distinct backup refs for `a/b` and `a-b`, got: {refs}"
        );
    }

    /// Git can't store `refs/wt-backup/feature` beside
    /// `refs/wt-backup/feature/login`, and an old backup outlives its branch.
    #[rstest::rstest]
    #[case("feature", "feature/login", "feature+login+")]
    #[case("feature/login", "feature", "feature+")]
    #[case("a", "a/{b}/c", "a+{b}+c+")]
    fn create_safety_backup_beside_a_conflicting_backup(
        #[case] old: &str,
        #[case] new: &str,
        #[case] fallback: &str,
    ) {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(test.root_path());
        for (branch, ref_name) in [(old, old), (new, fallback)] {
            test.run_git(&["switch", "-c", branch]);
            let backup = wt.create_safety_backup(branch).unwrap();
            assert_eq!(backup.ref_name, format!("refs/wt-backup/{ref_name}"));
            assert_eq!(
                test.git_output(&["rev-parse", &backup.ref_name]),
                backup.sha
            );
            test.run_git(&["switch", "main"]);
            test.run_git(&["branch", "-D", branch]);
        }
    }

    #[test]
    fn create_removal_backup_on_unborn_branch_has_no_parent() {
        // An unborn branch has no HEAD commit to parent the backup, but still
        // names the ref the backup goes to.
        let test = TestRepo::with_initial_commit();
        test.run_git(&["switch", "--orphan", "fresh"]);
        std::fs::write(test.root_path().join("new.txt"), "unborn work").unwrap();
        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(test.root_path());

        let backup = wt.create_removal_backup("fresh (remove --force)").unwrap();

        assert_eq!(backup.ref_name, "refs/wt-backup/fresh");
        assert_eq!(
            test.git_output(&["show", "refs/wt-backup/fresh:new.txt"]),
            "unborn work"
        );
        assert_eq!(test.git_output(&["rev-list", "--count", &backup.sha]), "1");
    }

    #[test]
    fn prewarm_at_populates_global_caches_for_a_fresh_repository() {
        // `Repository::prewarm_at` is the eager merge: one rev-parse fills
        // `GIT_COMMON_DIR_CACHE` (so the next `Repository::at` is free) and
        // the process-wide worktree maps (`WORKTREE_ROOTS`, `GIT_DIRS`,
        // `CURRENT_BRANCHES`) so a `prewarm_info` call from a fresh
        // Repository hits memory.
        let test = TestRepo::with_initial_commit();
        Repository::prewarm_at(test.root_path());

        // Sentinel-based check: a freshly-built `Repository` has nothing of
        // its own to short-circuit `prewarm_info`. Mutating the process-wide
        // entry — which `prewarm_at` just populated — and observing that
        // `prewarm_info` returns the sentinel proves the fast path consults
        // the global map (no refork).
        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(test.root_path());
        let sentinel = std::path::PathBuf::from("/nonexistent/prewarm-at-sentinel");
        super::super::WORKTREE_ROOTS.insert(wt.path().to_path_buf(), sentinel.clone());

        let info = wt.prewarm_info().unwrap();
        assert_eq!(info.root.as_deref(), Some(sentinel.as_path()));
    }

    #[test]
    fn prewarm_info_leaves_head_fields_unresolved_on_unborn_branch() {
        // TestRepo::new() runs `git init -b main` but makes no commits, so HEAD is unborn.
        let test = TestRepo::new();
        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(test.root_path());

        let info = wt.prewarm_info().unwrap();

        assert!(info.is_inside);
        assert!(info.root.is_some(), "toplevel lands even on unborn HEAD");
        assert!(info.git_dir.is_some(), "git-dir lands even on unborn HEAD");
        assert!(
            info.current_branch.is_none(),
            "batch failed, branch cache left to `symbolic-ref` fallback"
        );

        // `branch()` fallback still resolves the unborn branch name through
        // `symbolic-ref --short HEAD`, independently of the batch.
        assert_eq!(wt.branch().unwrap().as_deref(), Some("main"));
        // An unborn HEAD has no commit OID.
        assert!(wt.head_sha().unwrap().is_none());
    }

    #[test]
    fn working_tree_diff_stats_with_untracked_counts_untracked_and_preserves_real_index() {
        // Two-line untracked file plus a one-line tracked modification:
        // the with-untracked variant must sum both, while the real index
        // must remain byte-identical (the temp-index trick is the
        // mechanism — this test guards that contract).
        let test = TestRepo::with_initial_commit();
        std::fs::write(test.root_path().join("tracked.txt"), "old\n").unwrap();
        test.run_git(&["add", "tracked.txt"]);
        test.run_git(&["commit", "-m", "add tracked"]);

        std::fs::write(test.root_path().join("tracked.txt"), "new\n").unwrap();
        std::fs::write(test.root_path().join("untracked.txt"), "a\nb\n").unwrap();

        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(test.root_path());
        let real_index = wt.git_dir().unwrap().join("index");
        let index_before = std::fs::read(&real_index).unwrap();

        // Tracked-only path skips the untracked file entirely.
        let tracked_only = wt.working_tree_diff_stats().unwrap();
        assert_eq!(tracked_only.added, 1);
        assert_eq!(tracked_only.deleted, 1);

        let with_untracked = wt.working_tree_diff_stats_with_untracked().unwrap();
        assert_eq!(with_untracked.added, 3, "1 modified line + 2 untracked");
        assert_eq!(with_untracked.deleted, 1);

        let index_after = std::fs::read(&real_index).unwrap();
        assert_eq!(
            index_before, index_after,
            "real index must not be mutated by the temp-index path"
        );
    }

    /// Another command's temporary directory mid-creation or mid-removal, in a
    /// system temp directory inside the worktree: its `.gitignore` is gone but
    /// `owner` remains.
    fn write_unprotected_temp_dirs(root: &Path) {
        for name in [
            "local-tmp/worktrunk-temp-index-QIDqKX",
            "local-tmp/worktrunk-list-objects-QIDqKX",
        ] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("owner"), "").unwrap();
        }
        std::fs::write(root.join("loose.txt"), "a\nb\n").unwrap();
    }

    #[test]
    fn untracked_registration_skips_worktrunk_temp_dirs_without_gitignore() {
        let test = TestRepo::with_initial_commit();
        write_unprotected_temp_dirs(test.root_path());
        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(test.root_path());

        let index = wt.temp_index_with_untracked().unwrap();
        let listed = index.run_command(["ls-files"]).unwrap();
        assert!(listed.contains("loose.txt"), "{listed:?}");
        assert!(!listed.contains("local-tmp"), "{listed:?}");

        let stats = wt.working_tree_diff_stats_with_untracked().unwrap();
        assert_eq!(stats.added, 2, "only loose.txt's lines");
    }

    #[test]
    fn untracked_registration_with_only_worktrunk_temp_dirs_registers_nothing() {
        let test = TestRepo::with_initial_commit();
        write_unprotected_temp_dirs(test.root_path());
        std::fs::remove_file(test.root_path().join("loose.txt")).unwrap();
        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(test.root_path());

        let index = wt.temp_index_with_untracked().unwrap();
        let listed = index.run_command(["ls-files"]).unwrap();
        assert!(!listed.contains("local-tmp"), "{listed:?}");
        assert_eq!(
            wt.working_tree_diff_stats_with_untracked().unwrap(),
            LineDiff::default()
        );
    }

    #[test]
    fn working_tree_diff_stats_without_untracked_files_still_finds_renames() {
        let test = TestRepo::with_initial_commit();
        let source = (1..=100)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(test.root_path().join("source.txt"), format!("{source}\n")).unwrap();
        test.run_git(&["add", "source.txt"]);
        test.run_git(&["commit", "-m", "add source"]);
        test.run_git(&["config", "diff.renames", "false"]);

        std::fs::create_dir(test.root_path().join("moved")).unwrap();
        test.run_git(&["mv", "source.txt", "moved/source.txt"]);

        let repo = Repository::at(test.root_path()).unwrap();
        assert_eq!(
            repo.current_worktree()
                .working_tree_diff_stats_with_untracked()
                .unwrap(),
            LineDiff::default(),
            "@± uses one rename policy whether or not untracked files exist"
        );
    }

    #[test]
    fn working_tree_diff_stats_with_untracked_reports_only_a_moves_line_delta() {
        let test = TestRepo::with_initial_commit();
        let source = (1..=100)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(test.root_path().join("source.txt"), format!("{source}\n")).unwrap();
        test.run_git(&["add", "source.txt"]);
        test.run_git(&["commit", "-m", "add source"]);

        std::fs::create_dir(test.root_path().join("moved")).unwrap();
        std::fs::rename(
            test.root_path().join("source.txt"),
            test.root_path().join("moved/source.txt"),
        )
        .unwrap();

        let repo = Repository::at(test.root_path())
            .unwrap()
            .redirect_objects_for_observation()
            .unwrap();
        let wt = repo.current_worktree();
        let real_index = wt.git_dir().unwrap().join("index");
        let index_before = std::fs::read(&real_index).unwrap();
        let objects_before = test.git_output(&["count-objects", "-v"]);

        assert_eq!(
            wt.working_tree_diff_stats_with_untracked().unwrap(),
            LineDiff::default(),
            "an exact move changes paths but no lines"
        );

        let mut moved = source.lines().map(str::to_string).collect::<Vec<_>>();
        moved[49] = "changed line".to_string();
        moved.push("added line".to_string());
        std::fs::write(
            test.root_path().join("moved/source.txt"),
            format!("{}\n", moved.join("\n")),
        )
        .unwrap();
        assert_eq!(
            wt.working_tree_diff_stats_with_untracked().unwrap(),
            LineDiff {
                added: 2,
                deleted: 1,
            },
            "an edited move reports only the edits"
        );

        assert_eq!(std::fs::read(&real_index).unwrap(), index_before);
        assert_eq!(test.git_output(&["count-objects", "-v"]), objects_before);
    }

    #[cfg(unix)]
    #[test]
    fn working_tree_diff_stats_with_untracked_preserves_rename_path_bytes() {
        let test = TestRepo::with_initial_commit();
        let source = "source\tname\n.txt";
        let destination = "moved\tname\n.txt";
        std::fs::write(test.root_path().join(source), "one\ntwo\nthree\n").unwrap();
        test.run_git(&["add", source]);
        test.run_git(&["commit", "-m", "add unusual path"]);
        std::fs::rename(
            test.root_path().join(source),
            test.root_path().join(destination),
        )
        .unwrap();

        let repo = Repository::at(test.root_path())
            .unwrap()
            .redirect_objects_for_observation()
            .unwrap();
        assert_eq!(
            repo.current_worktree()
                .working_tree_diff_stats_with_untracked()
                .unwrap(),
            LineDiff::default()
        );
    }

    #[cfg(unix)]
    #[test]
    fn working_tree_diff_stats_with_untracked_counts_pathspec_magic_names() {
        // `ls-files` reports names verbatim; registering them must not read
        // `:x` as pathspec magic or `[1]` as a glob.
        let test = TestRepo::with_initial_commit();
        for name in [":x", "b[1].txt", "*"] {
            std::fs::write(test.root_path().join(name), "one\ntwo\n").unwrap();
        }

        let repo = Repository::at(test.root_path()).unwrap();
        assert_eq!(
            repo.current_worktree()
                .working_tree_diff_stats_with_untracked()
                .unwrap(),
            LineDiff {
                added: 6,
                deleted: 0
            }
        );
    }

    fn sparse_checkout_with_untracked_file() -> TestRepo {
        let test = TestRepo::with_initial_commit();
        std::fs::create_dir_all(test.root_path().join("visible")).unwrap();
        std::fs::create_dir_all(test.root_path().join("hidden")).unwrap();
        std::fs::write(test.root_path().join("visible/tracked.txt"), "base\n").unwrap();
        std::fs::write(test.root_path().join("hidden/tracked.txt"), "base\n").unwrap();
        test.run_git(&["add", "visible/tracked.txt", "hidden/tracked.txt"]);
        test.run_git(&["commit", "-m", "add sparse fixture"]);
        test.run_git(&["sparse-checkout", "init", "--cone"]);
        test.run_git(&["sparse-checkout", "set", "visible"]);

        std::fs::create_dir_all(test.root_path().join("hidden")).unwrap();
        std::fs::write(test.root_path().join("hidden/loose.txt"), "loose\n").unwrap();

        test
    }

    #[test]
    fn working_tree_diff_stats_with_untracked_crosses_sparse_checkout_boundary() {
        let test = sparse_checkout_with_untracked_file();

        let repo = Repository::at(test.root_path()).unwrap();
        let stats = repo
            .current_worktree()
            .working_tree_diff_stats_with_untracked()
            .unwrap();
        assert_eq!(stats.added, 1);
        assert_eq!(stats.deleted, 0);
    }

    #[test]
    fn temp_index_stage_all_preserves_sparse_checkout_boundary() {
        let test = sparse_checkout_with_untracked_file();

        let repo = Repository::at(test.root_path()).unwrap();
        let idx = repo.current_worktree().temp_index().unwrap();
        let err = idx
            .stage(crate::config::StageMode::All, Vec::new())
            .expect_err("temporary staging must mirror real git add -A");
        let cmd_err = crate::git::CommandError::find_in(&err)
            .expect("sparse-boundary refusal should remain a CommandError");
        assert_eq!(cmd_err.command_string(), "git add -A");
    }

    #[test]
    fn tracked_worktree_tree_crosses_sparse_checkout_boundary() {
        let test = sparse_checkout_with_untracked_file();
        std::fs::write(test.root_path().join("hidden/tracked.txt"), "changed\n").unwrap();

        let repo = Repository::at(test.root_path()).unwrap();
        let tree = repo
            .current_worktree()
            .write_tracked_worktree_tree()
            .unwrap();
        let files = test.git_output(&["ls-tree", "-r", "--name-only", &tree]);
        assert_eq!(
            files.lines().collect::<Vec<_>>(),
            ["file.txt", "hidden/tracked.txt", "visible/tracked.txt"]
        );
    }

    #[test]
    fn working_tree_diff_stats_with_untracked_unborn_head_is_command_error() {
        // With an unborn HEAD the tracked diff cannot resolve its comparison
        // revision. The failure must surface as a typed `CommandError`.
        let test = TestRepo::new();
        std::fs::write(test.root_path().join("new.txt"), "hello\n").unwrap();
        let repo = Repository::at(test.root_path()).unwrap();

        let err = repo
            .current_worktree()
            .working_tree_diff_stats_with_untracked()
            .unwrap_err();
        let cmd_err =
            crate::git::CommandError::find_in(&err).expect("error should carry a CommandError");
        assert!(
            cmd_err
                .command_string()
                .starts_with("git diff-index --ignore-submodules=none --shortstat --find-renames --end-of-options HEAD")
        );
    }

    #[test]
    fn temp_index_tolerates_missing_real_index() {
        // A worktree whose `<gitdir>/index` file is absent must not error
        // when callers ask for a temp index — git itself treats a missing
        // index as empty, and the working-tree conflict task used to surface
        // this as a misleading `working-tree conflict check (Failed to copy
        // index file)` footer.
        let test = TestRepo::with_initial_commit();
        std::fs::write(test.root_path().join("tracked.txt"), "hello\n").unwrap();
        std::fs::write(test.root_path().join("untracked.txt"), "world\n").unwrap();

        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(test.root_path());
        let real_index = wt.git_dir().unwrap().join("index");
        std::fs::remove_file(&real_index).unwrap();
        assert!(!real_index.exists(), "precondition: real index removed");

        // (a) temp_index() succeeds without <gitdir>/index.
        let idx = wt
            .temp_index()
            .expect("temp_index tolerates missing real index");

        // (b) git add -A against the resulting temp index produces a tree
        // containing the working-tree files.
        idx.stage(crate::config::StageMode::All, Vec::new())
            .unwrap();
        let tree_sha = idx.write_tree().unwrap();
        let ls_tree = Cmd::new("git")
            .args(["ls-tree", "-r", "--name-only", &tree_sha])
            .current_dir(test.root_path())
            .run()
            .unwrap();
        let mut names: Vec<&str> = std::str::from_utf8(&ls_tree.stdout)
            .unwrap()
            .lines()
            .collect();
        names.sort();
        assert_eq!(names, vec!["file.txt", "tracked.txt", "untracked.txt"]);

        // (c) the real index is still absent afterward.
        assert!(
            !real_index.exists(),
            "temp_index must not resurrect the real index"
        );
        let temporary_directory = idx.path().parent().unwrap().to_path_buf();
        drop(idx);
        assert!(
            !temporary_directory.exists(),
            "dropping an index must remove its directory, including the open owner file"
        );
    }

    /// Create a committed file (`file.txt`, `"before\n"`) then overwrite it
    /// with the same byte length (`"edited\n"`) and backdate both `file.txt`
    /// and `.git/index` to the same clock tick (with `core.trustctime=false`),
    /// exercising Git's racy-index check.
    fn setup_racy_edit_repo() -> TestRepo {
        let test = TestRepo::with_initial_commit();
        // A test can't put the edit's ctime in the same tick.
        test.run_git(&["config", "core.trustctime", "false"]);
        let tick = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let backdate = |path: &Path| {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(tick).unwrap();
        };
        let file = test.root_path().join("file.txt");

        std::fs::write(&file, "before\n").unwrap();
        backdate(&file);
        test.run_git(&["add", "file.txt"]);
        test.run_git(&["commit", "-m", "Add file"]);
        backdate(&file);
        test.run_git(&["update-index", "--refresh"]);

        std::fs::write(&file, "edited\n").unwrap();
        backdate(&file);
        let repo = Repository::at(test.root_path()).unwrap();
        let index = repo.current_worktree().git_dir().unwrap().join("index");
        backdate(&index);
        test
    }

    /// Git compares the content of a file whose mtime isn't older than the
    /// index's, since an edit in the same clock tick leaves its stat data alone.
    /// A copied index newer than the original would skip that comparison and
    /// miss the edit across every `TempIndex` caller.
    #[test]
    fn temp_index_callers_see_racy_same_tick_edit() {
        let test = setup_racy_edit_repo();
        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.worktree_at(test.root_path());

        assert!(
            wt.has_committable_changes(crate::config::StageMode::Tracked)
                .unwrap()
        );
        assert!(
            wt.has_committable_changes(crate::config::StageMode::All)
                .unwrap()
        );

        let tracked_tree = wt.write_tracked_worktree_tree().unwrap();
        assert_eq!(
            test.git_output(&["show", &format!("{tracked_tree}:file.txt")]),
            "edited"
        );

        assert_eq!(
            wt.working_tree_diff_stats_with_untracked().unwrap(),
            LineDiff {
                added: 1,
                deleted: 1,
            }
        );

        // Also when an untracked file causes `git add --intent-to-add` to
        // rewrite the temporary index file.
        std::fs::write(test.root_path().join("new.txt"), "one\ntwo\n").unwrap();
        assert_eq!(
            wt.working_tree_diff_stats_with_untracked().unwrap(),
            LineDiff {
                added: 3,
                deleted: 1,
            }
        );

        let backup = wt.create_removal_backup("main (remove --force)").unwrap();
        assert_eq!(
            test.git_output(&["show", &format!("{}:file.txt", backup.sha)]),
            "edited"
        );
    }

    #[test]
    fn working_tree_diff_stats_with_untracked_from_subdirectory() {
        let test = TestRepo::with_initial_commit();
        let subdir = test.root_path().join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        std::fs::write(subdir.join("new.txt"), "a\nb\n").unwrap();
        std::fs::write(test.root_path().join("top.txt"), "c\n").unwrap();

        let repo = Repository::at(&subdir).unwrap();
        assert_eq!(
            repo.current_worktree()
                .working_tree_diff_stats_with_untracked()
                .unwrap(),
            LineDiff {
                added: 3,
                deleted: 0,
            }
        );
    }

    #[test]
    fn stage_tracked_with_empty_index_and_nested_worktree() {
        let mut test = TestRepo::with_initial_commit();
        test.add_worktree_at_path("nested", &test.root_path().join(".worktrees/nested"));
        // Remove every tracked file so the index is empty (`git add -u -- :(top)`
        // would exit 128 here).
        test.run_git(&["rm", "-q", "file.txt"]);

        let repo = Repository::at(test.root_path()).unwrap();
        let wt = repo.current_worktree();
        assert!(
            wt.has_committable_changes(crate::config::StageMode::Tracked)
                .unwrap()
        );
        wt.staged_temp_index(crate::config::StageMode::Tracked)
            .unwrap();
        wt.stage(crate::config::StageMode::Tracked).unwrap();
        assert!(
            !test
                .git_output(&["ls-files", "--stage"])
                .contains(".worktrees")
        );

        // Also on an unborn branch (empty index, no staged changes, only a
        // nested worktree).
        test.run_git(&["switch", "--orphan", "empty-branch"]);
        test.run_git(&["rm", "-rf", "--ignore-unmatch", "."]);
        assert!(
            !wt.has_committable_changes(crate::config::StageMode::Tracked)
                .unwrap()
        );
        wt.stage(crate::config::StageMode::Tracked).unwrap();
    }

    #[test]
    fn populated_gitlinks_from_subdir_and_fails_closed_on_unreadable_dir() {
        let test = TestRepo::with_initial_commit();
        let head = test.git_output(&["rev-parse", "HEAD"]);
        test.run_git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},stray"),
        ]);
        let stray = test.root_path().join("stray");
        std::fs::create_dir_all(&stray).unwrap();
        let subdir = test.root_path().join("sub");
        std::fs::create_dir_all(&subdir).unwrap();
        test.run_git(&["commit", "-m", "Add unmapped gitlink"]);

        let repo = Repository::at(&subdir).unwrap();
        let wt = repo.current_worktree();
        // Empty gitlink directory is ignored.
        assert!(wt.populated_gitlinks().unwrap().is_empty());

        // Populated gitlink is found even when queried from a subdirectory.
        std::fs::write(stray.join("notes.txt"), "data").unwrap();
        assert_eq!(
            wt.populated_gitlinks().unwrap(),
            vec![std::path::PathBuf::from("stray")]
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stray, std::fs::Permissions::from_mode(0o000)).unwrap();
            let unreadable = std::fs::read_dir(&stray).is_err();
            if unreadable {
                let err = wt.populated_gitlinks().unwrap_err();
                assert!(
                    err.to_string().contains("Failed to read gitlink directory"),
                    "expected fail-closed error, got: {err:#}"
                );
            }
            std::fs::set_permissions(&stray, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}
