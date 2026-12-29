//! Git config, hints, marker, and default branch operations for Repository.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

use anyhow::Context;
use color_print::cformat;

use crate::config::{LoadError, ProjectConfig};

use crate::git::CommandError;
use crate::path::format_path_for_display;

use super::{DefaultBranchName, GitError, Repository, Selector};

/// How long `git ls-remote` may run before default-branch detection gives up.
///
/// The query normally answers in 100 ms–2 s, and until this bound nothing
/// limited how long it could take *not* to answer: an unanswered SYN costs
/// ~127 s per address on Linux (`tcp_syn_retries=6`) and git tries each of a
/// host's addresses in turn, so a remote behind a dropped VPN or a dead host
/// stalled `wt list --full` and `wt switch` for minutes. The bound is far
/// above a slow-but-working handshake and far below that, so it separates the
/// two cases without a judgement call.
const REMOTE_DETECTION_TIMEOUT: Duration = Duration::from_secs(10);

/// How long [`Repository::write_config`] retries while another process holds
/// `config.lock`. Matches Git 2.56+'s default `core.configLockTimeout` (1 s)
/// so older Gits get the same wait and newer Gits do not wait twice.
const CONFIG_LOCK_BUDGET: Duration = Duration::from_secs(1);

/// Pause between `config.lock` retry attempts.
const CONFIG_LOCK_RETRY_DELAY: Duration = Duration::from_millis(25);

/// Outcome of the remote half of default-branch detection.
enum RemoteDetection {
    /// The remote — or git's local `<remote>/HEAD` cache for it — named a branch.
    Found(String),
    /// There is no remote, or the query failed — no HEAD, no such repository,
    /// an offline laptop. Whatever the local branches say stands in, and it is
    /// cached: `ls-remote` exits 128 for all of those alike, so telling a
    /// down network from a remote that simply has no HEAD would mean reading
    /// git's error text, and re-querying on every command is the cost the
    /// cache exists to avoid. Only a timeout separates cleanly, via
    /// `ErrorKind::TimedOut`.
    Unavailable,
    /// The query hit [`REMOTE_DETECTION_TIMEOUT`]. The default branch is
    /// unknown rather than absent, so local inference answers this invocation
    /// but is not written to `worktrunk.default-branch`: a guess made while
    /// the network was down would otherwise outlive the outage, and the
    /// persisted cache is exactly what stops later calls from re-detecting.
    TimedOut,
}

/// Exit codes Git returns on transient config-file contention.
///
/// Every platform exits `-1` (`255` on Unix) when `config.lock` is held. On
/// Windows, replacing `.git/config` via `commit_lock_file` also fails
/// concurrent processes with exit `4` (`CONFIG_NO_WRITE`) or `128` (`unable to
/// access '.git/config': Permission denied`; see `src/git/ref_deletion.rs`).
/// `--remove-section` also exits `128` when a branch has no config section, so
/// it skips the `128` retry to avoid stalling unpushed branch deletions for the
/// full budget.
#[cfg(windows)]
fn is_retryable_config_write_exit(code: Option<i32>, args: &[&str]) -> bool {
    matches!(code, Some(255 | -1 | 4)) || (code == Some(128) && !args.contains(&"--remove-section"))
}

#[cfg(not(windows))]
fn is_retryable_config_write_exit(code: Option<i32>, _args: &[&str]) -> bool {
    matches!(code, Some(255 | -1))
}

/// Whether a command failed by exceeding its [`crate::shell_exec::Cmd::timeout`].
///
/// `Cmd::run` reports the kill as an [`std::io::Error`], which `anyhow`
/// context wraps but preserves in the chain.
fn timed_out(err: &anyhow::Error) -> bool {
    err.downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
}

impl Repository {
    /// Get a git config value. Returns None if the key doesn't exist.
    ///
    /// Reads from the bulk config map populated by the private
    /// `all_config()` accessor. Returns an error only if the bulk read
    /// itself fails (corrupt config, git subprocess failure).
    pub fn config_value(&self, key: &str) -> anyhow::Result<Option<String>> {
        self.config_last(key)
    }

    /// Set a git config value.
    ///
    /// Writes to the on-disk config AND updates the bulk config map if
    /// populated, so subsequent in-process reads see the new value.
    pub fn set_config(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.set_config_value(key, value)
    }

    /// Unset a git config value.
    ///
    /// Returns `true` if the key was cleared, `false` if it didn't exist.
    /// Removes the key from the bulk config map if populated.
    pub fn unset_config(&self, key: &str) -> anyhow::Result<bool> {
        self.unset_config_value(key)
    }

    /// Write a config value and keep the bulk config map coherent.
    ///
    /// Every writer in the codebase routes through this helper so that a
    /// `set` followed by a `get` in the same process sees the new value —
    /// the bulk map is updated in-memory when populated, in addition to the
    /// on-disk `git config` write.
    ///
    /// Map keys are canonicalized to match git's emitted form (section +
    /// variable lowercased, subsection preserved) so writes with mixed-case
    /// variable names (e.g. `branch.<name>.pushRemote`) land under the same
    /// key `config_last` looks up. Without this, a later `--list -z`
    /// populate would emit the canonical form while this insert would leave
    /// behind a stale duplicate under the literal form.
    ///
    /// Waits while another process holds `config.lock` (see
    /// [`Self::write_config`]).
    pub(super) fn set_config_value(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.write_config_ok(&["config", key, value])?;
        self.cache_config_value(key, Some(value));
        Ok(())
    }

    /// Run a `git config` write through [`Self::write_config`], failing if
    /// git exits nonzero.
    fn write_config_ok(&self, args: &[&str]) -> anyhow::Result<()> {
        let output = self.write_config(args)?;
        if !output.status.success() {
            return Err(CommandError::from_failed_output("git", args, &output).into());
        }
        Ok(())
    }

    /// Run a `git config` write, retrying while another process holds
    /// `config.lock`.
    fn write_config(&self, args: &[&str]) -> anyhow::Result<Output> {
        self.write_config_within(args, CONFIG_LOCK_BUDGET)
    }

    /// Run a `git config` write, retrying on transient config-file contention
    /// until `budget` elapses.
    ///
    /// Git exits with `-1` (`255` on Unix) when it cannot take `config.lock` —
    /// both when another writer holds the lock and when the target directory is
    /// not writable. On Windows, replacing `.git/config` via `commit_lock_file`
    /// can also fail a concurrent writer opening or committing the file with
    /// exit `128` (`unable to access '.git/config': Permission denied`; see
    /// `src/git/ref_deletion.rs`) or `4` (`CONFIG_NO_WRITE`).
    ///
    /// The happy path runs one command with no extra filesystem probes. Only
    /// after a retryable failure does the loop check cancellation and (once, on
    /// Unix) whether the target config's parent directory is writable,
    /// returning immediately on read-only repositories instead of retrying
    /// until `budget` expires.
    fn write_config_within(&self, args: &[&str], budget: Duration) -> anyhow::Result<Output> {
        let deadline = Instant::now() + budget;
        let mut checked_writable = false;
        loop {
            let output = self.run_command_output(args)?;
            if !is_retryable_config_write_exit(output.status.code(), args) {
                return Ok(output);
            }
            #[cfg(unix)]
            crate::signal_forwarder::check_cancelled()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(output);
            }
            if !checked_writable {
                checked_writable = true;
                if !self.config_dir_writable() {
                    return Ok(output);
                }
            }
            std::thread::sleep(CONFIG_LOCK_RETRY_DELAY.min(remaining));
            #[cfg(unix)]
            crate::signal_forwarder::check_cancelled()?;
        }
    }

    /// Whether the directory where Git will create `config.lock` is writable.
    ///
    /// Called only on the error path after exit `255 | -1`. Resolves
    /// `GIT_CONFIG` when set (matching `git config`'s target) and follows
    /// symlinks on the target file, since Git places `<resolved>.lock` beside
    /// the symlink target.
    #[cfg(unix)]
    fn config_dir_writable(&self) -> bool {
        self.config_dir_writable_for(std::env::var_os("GIT_CONFIG"))
    }

    #[cfg(unix)]
    fn config_dir_writable_for(&self, git_config_env: Option<std::ffi::OsString>) -> bool {
        let config = match git_config_env.filter(|v| !v.is_empty()) {
            Some(path) => self.discovery_path.join(path),
            None => self.git_common_dir().join("config"),
        };
        let resolved = std::fs::canonicalize(&config).unwrap_or(config);
        resolved
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .is_none_or(|parent| rustix::fs::access(parent, rustix::fs::Access::WRITE_OK).is_ok())
    }

    #[cfg(not(unix))]
    fn config_dir_writable(&self) -> bool {
        true
    }

    /// Mirror a known on-disk value for `key` into the bulk config map, if
    /// populated: `Some` replaces its values, `None` removes the key.
    fn cache_config_value(&self, key: &str, value: Option<&str>) {
        let Some(lock) = self.cache.all_config.get() else {
            return;
        };
        let canonical = super::canonical_config_key(key);
        let mut map = lock.write().unwrap();
        match value {
            Some(value) => {
                map.insert(canonical, vec![value.to_string()]);
            }
            // `shift_remove` preserves remaining order (swap_remove would
            // reorder); order matters for `primary_remote` which picks the
            // first remote with a configured URL.
            None => {
                map.shift_remove(&canonical);
            }
        }
    }

    /// Unset every value for a config key and keep the bulk config map coherent.
    ///
    /// Returns `true` if the key was cleared, `false` if it didn't exist.
    /// Propagates actual git config errors (corrupt config, permission denied).
    ///
    /// Removes the canonical form (matching what git emits) to stay in
    /// sync with `set_config_value` and `config_last`.
    pub(super) fn unset_config_value(&self, key: &str) -> anyhow::Result<bool> {
        // --unset also returns 5 for repeated values without removing them.
        // --unset-all makes 5 unambiguously mean that the key was absent.
        let args = ["config", "--unset-all", key];
        let output = self.write_config(&args)?;
        let existed = if output.status.success() {
            true
        } else if output.status.code() == Some(5) {
            // --unset-all exit code 5 = key didn't exist
            false
        } else {
            return Err(CommandError::from_failed_output("git", &args, &output).into());
        };
        self.cache_config_value(key, None);
        Ok(existed)
    }

    /// Read matching config entries without using newlines as record boundaries.
    ///
    /// `git config --null --get-regexp` emits `key\nvalue\0` records, so values
    /// containing newlines remain intact. Valueless keys are emitted as
    /// `key\0` and read as `"true"`, git's boolean reading of them (see
    /// `parse_config_list_z`). When a key has multiple values, the last value
    /// wins, matching the other config readers.
    pub fn config_regexp_entries(&self, pattern: &str) -> anyhow::Result<Vec<(String, String)>> {
        let args = ["config", "--null", "--get-regexp", pattern];
        let output = self.run_command_output(&args)?;
        if output.status.success() {
            Ok(super::parse_config_list_z(&output.stdout)
                .into_iter()
                .filter_map(|(key, values)| values.into_iter().last().map(|value| (key, value)))
                .collect())
        } else if output.status.code() == Some(1) {
            Ok(Vec::new())
        } else {
            Err(CommandError::from_failed_output("git", &args, &output).into())
        }
    }

    /// Read a user-defined marker from `worktrunk.state.<branch>.marker` in git config.
    ///
    /// Markers are stored as JSON: `{"marker": "text", "set_at": unix_timestamp}`.
    pub fn branch_marker(&self, branch: &str) -> Option<String> {
        #[derive(serde::Deserialize)]
        struct MarkerValue {
            marker: Option<String>,
        }

        let raw = self
            .config_last(&format!("worktrunk.state.{branch}.marker"))
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())?;
        let parsed: MarkerValue = serde_json::from_str(&raw).ok()?;
        parsed.marker
    }

    /// Drop the marker of a branch `wt` just deleted or created.
    ///
    /// Markers are keyed by branch name in shared git config, so one left
    /// behind by a deleted branch would reappear on a later branch reusing the
    /// name. Best effort: the branch change already happened, so a failed
    /// unset is logged rather than surfaced.
    pub fn clear_branch_marker(&self, branch: &str) {
        // `<name>.vars.marker` is also branch `<name>`'s var `marker`; only
        // marker JSON belongs to `branch` (as in `clear_all_markers`).
        if self.branch_marker(branch).is_none() {
            return;
        }
        if let Err(e) = self.unset_config(&format!("worktrunk.state.{branch}.marker")) {
            tracing::debug!(error = %e, "Failed to clear marker for branch {branch}: {e}");
        }
    }

    /// Remove the config of a branch `wt` just deleted: its marker, and the
    /// `branch.<name>` section, as `git branch -D` does. Left behind, the
    /// section would give a later branch reusing the name the old upstream.
    /// Best effort, as [`Self::clear_branch_marker`] is.
    pub(in crate::git) fn remove_branch_config(&self, branch: &str) {
        self.clear_branch_marker(branch);
        // Also fails when the branch has no section, as one never pushed
        // usually doesn't.
        let section = format!("branch.{branch}");
        if let Err(e) = self.write_config_ok(&["config", "--remove-section", &section]) {
            tracing::debug!(error = %e, "No config section removed for branch {branch}: {e}");
        }
    }

    /// Read user-defined branch-keyed marker.
    pub fn user_marker(&self, branch: Option<&str>) -> Option<String> {
        branch.and_then(|branch| self.branch_marker(branch))
    }

    /// Get all vars entries for a branch, sorted by key name.
    ///
    /// Returns a `BTreeMap` so it serializes to a minijinja object for template access
    /// via `{{ vars.key }}`.
    ///
    /// Reads git config directly — **not** via the bulk `all_config` cache —
    /// because hook/alias templates render at execution time and depend on
    /// seeing writes that earlier pipeline steps made via their own
    /// `git config` subprocesses. Those external writes don't round-trip
    /// through our coherent `set_config_value` helper.
    pub fn vars_entries(&self, branch: &str) -> std::collections::BTreeMap<String, String> {
        let escaped = regex::escape(branch);
        // Variable names can't contain a dot, so anchoring past one keeps
        // out the vars of a branch named `{branch}.vars.<x>`.
        let pattern = format!(r"^worktrunk\.state\.{escaped}\.vars\.[^.]+$");
        let prefix = format!("worktrunk.state.{branch}.vars.");
        self.config_regexp_entries(&pattern)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(config_key, value)| {
                let key = config_key.strip_prefix(&prefix)?;
                Some((key.to_string(), value))
            })
            .collect()
    }

    /// Get all vars entries across all branches in a single git call.
    ///
    /// Returns a map of branch → (key → value). Reads git config directly
    /// (see [`Self::vars_entries`] for rationale) but still uses one
    /// `git config --get-regexp` rather than N per-branch calls.
    pub fn all_vars_entries(
        &self,
    ) -> std::collections::HashMap<String, std::collections::BTreeMap<String, String>> {
        let entries = self
            .config_regexp_entries(r"^worktrunk\.state\..+\.vars\.")
            .unwrap_or_default();

        let mut result: std::collections::HashMap<
            String,
            std::collections::BTreeMap<String, String>,
        > = std::collections::HashMap::new();
        for (config_key, value) in entries {
            let (branch, key) =
                parse_vars_config_key(&config_key).expect("config key matched vars pattern");
            result
                .entry(branch.to_string())
                .or_default()
                .insert(key.to_string(), value);
        }
        result
    }

    /// Get all vars entries across all branches from the bulk config snapshot.
    ///
    /// Unlike [`Self::all_vars_entries`], this reads the in-memory
    /// `Repository::all_config` map and spawns no subprocess. The snapshot
    /// is loaded once per process, so writes made by other processes after
    /// that load are invisible — coherent for a single read like `wt list`
    /// rendering, wrong for hook/alias pipelines that must observe writes
    /// from earlier steps (those use [`Self::vars_entries`]).
    pub fn all_vars_from_snapshot(
        &self,
    ) -> anyhow::Result<std::collections::HashMap<String, std::collections::BTreeMap<String, String>>>
    {
        self.subsection_map_from_snapshot(parse_vars_config_key)
    }

    /// Get all `branch.<name>.*` git config entries across all branches from
    /// the bulk config snapshot.
    ///
    /// Returns a map of branch → (key → value), reading the in-memory
    /// `Repository::all_config` map with no subprocess (see
    /// [`Self::all_vars_from_snapshot`] for the snapshot's coherence model).
    /// This surfaces the keys a user already stores under `branch.<name>.*` in
    /// git config — both convention keys (`branch.<name>.jira`) and the
    /// git-native `branch.<name>.description` — in `wt list` custom columns via
    /// `{{ git.branch.* }}`, the parallel namespace to `{{ vars.* }}`.
    pub fn all_branch_config_from_snapshot(
        &self,
    ) -> anyhow::Result<std::collections::HashMap<String, std::collections::BTreeMap<String, String>>>
    {
        self.subsection_map_from_snapshot(parse_branch_config_key)
    }

    /// Build a branch → (key → value) map from the bulk config snapshot,
    /// splitting each config key with `parse` (which returns `None` to skip a
    /// key). Backs both [`Self::all_vars_from_snapshot`] and
    /// [`Self::all_branch_config_from_snapshot`]. `parse_config_list_z`
    /// guarantees at least one value per key, so the last one is authoritative.
    fn subsection_map_from_snapshot(
        &self,
        parse: fn(&str) -> Option<(&str, &str)>,
    ) -> anyhow::Result<std::collections::HashMap<String, std::collections::BTreeMap<String, String>>>
    {
        let guard = self.all_config()?.read().unwrap();
        let mut result: std::collections::HashMap<
            String,
            std::collections::BTreeMap<String, String>,
        > = std::collections::HashMap::new();
        for (config_key, values) in guard.iter() {
            let Some((branch, key)) = parse(config_key) else {
                continue;
            };
            let value = values.last().cloned().unwrap_or_default();
            result
                .entry(branch.to_string())
                .or_default()
                .insert(key.to_string(), value);
        }
        Ok(result)
    }

    /// Record the worktree `wt switch` is leaving, so `wt switch -` can
    /// return to it.
    ///
    /// The branch and path go in
    /// [`switch_history_path`](Self::switch_history_path). The branch alone
    /// can't name a detached worktree, or the second checkout of a branch
    /// checked out twice; the path can. A detached worktree records no branch,
    /// so both fields always describe the same worktree, which is what
    /// [`switch_previous_worktree`](Self::switch_previous_worktree) checks.
    ///
    /// History lives in its own file rather than the repository's shared git
    /// config: every config write takes `config.lock`, so switches in parallel
    /// worktrees would fail concurrent config writers elsewhere. The file is
    /// replaced atomically, without a lock; concurrent switches leave the last
    /// writer's record, which is all a single-slot history can hold.
    pub fn record_switch_source(&self, path: &Path, branch: Option<&str>) -> anyhow::Result<()> {
        self.save_switch_history(&SwitchHistory {
            branch: branch.map(str::to_owned),
            path: Some(path.to_string_lossy().into_owned()),
        })
    }

    /// Set the previous branch outright (`wt config state previous-branch
    /// set`), dropping the path a switch recorded alongside the old one.
    pub fn set_switch_previous(&self, branch: &str) -> anyhow::Result<()> {
        self.save_switch_history(&SwitchHistory {
            branch: Some(branch.to_owned()),
            path: None,
        })
    }

    /// Forget the previous worktree. Returns whether anything was recorded.
    ///
    /// Also unsets the `worktrunk.history` and `worktrunk.history-path` keys
    /// older versions stored history in, which nothing else removes. Each is
    /// checked in the config snapshot first: `git config --unset-all` takes
    /// `config.lock` even for a missing key.
    pub fn clear_switch_previous(&self) -> anyhow::Result<bool> {
        let mut legacy = false;
        for key in ["worktrunk.history", "worktrunk.history-path"] {
            if self.config_last(key)?.is_some() {
                legacy |= self.unset_config(key)?;
            }
        }
        let file = self.switch_history_path();
        let removed = match std::fs::remove_file(&file) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("Failed to remove {}", format_path_for_display(&file))
                });
            }
        };
        Ok(legacy || removed)
    }

    /// The worktree `wt switch` last left, while it is still registered and
    /// still holds the branch recorded with it.
    ///
    /// `None` sends `wt switch -` to [`switch_previous`](Self::switch_previous)
    /// instead: the worktree is gone, its checkout changed since, or the
    /// history names a branch without a path.
    pub fn switch_previous_worktree(&self) -> anyhow::Result<Option<(PathBuf, Option<String>)>> {
        let history = self.load_switch_history()?;
        let Some(path) = &history.path else {
            return Ok(None);
        };
        let Some((path, branch)) = self.worktree_at_path(Path::new(path))? else {
            return Ok(None);
        };
        Ok((branch.as_deref() == history.branch()).then_some((path, branch)))
    }

    /// The branch `wt switch` last left, for `wt switch -`.
    ///
    /// Returns the branch we came from, enabling ping-pong switching.
    pub fn switch_previous(&self) -> Option<String> {
        self.load_switch_history().ok()?.branch().map(str::to_owned)
    }

    /// Read the switch history. A missing file means no history; so does an
    /// unparsable one, which the next switch overwrites.
    fn load_switch_history(&self) -> anyhow::Result<SwitchHistory> {
        let file = self.switch_history_path();
        match std::fs::read_to_string(&file) {
            Ok(content) => Ok(serde_json::from_str(&content).unwrap_or_default()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SwitchHistory::default()),
            Err(e) => {
                Err(e).with_context(|| format!("Failed to read {}", format_path_for_display(&file)))
            }
        }
    }

    fn save_switch_history(&self, history: &SwitchHistory) -> anyhow::Result<()> {
        let file = self.switch_history_path();
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(self.wt_dir())?;
            let content = serde_json::to_string(history).map_err(std::io::Error::other)?;
            crate::utils::write_atomically(&file, &content)
        };
        write().with_context(|| format!("Failed to write {}", format_path_for_display(&file)))
    }

    /// Check if a hint has been shown in this repo.
    ///
    /// Hints are stored as `worktrunk.hints.<name> = <count>` (an integer
    /// representing how many times the hint has been shown). The presence of
    /// the key — regardless of value — means the hint has been shown at least
    /// once.
    /// TODO: Could move to global git config if we accumulate more global hints.
    pub fn has_shown_hint(&self, name: &str) -> bool {
        self.config_last(&format!("worktrunk.hints.{name}"))
            .ok()
            .flatten()
            .is_some()
    }

    /// Return how many times a hint has been shown in this repo.
    ///
    /// Returns `0` when the key is missing. Legacy `"true"` values (written
    /// before the counter migration) parse as `0`, so the next
    /// [`mark_hint_shown`] increments them to `1` — the same as a fresh hint.
    /// This loses the "user has seen this before" signal for legacy entries,
    /// which is acceptable: the only consumer of the count is the
    /// shell-integration escalation at 5+, and a legacy user merely starts
    /// their counter from zero. `has_shown_hint` still returns `true` so any
    /// "first time" branches still skip.
    ///
    /// [`mark_hint_shown`]: Self::mark_hint_shown
    pub fn hint_count(&self, name: &str) -> u32 {
        self.config_last(&format!("worktrunk.hints.{name}"))
            .ok()
            .flatten()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0)
    }

    /// Mark a hint as shown in this repo, incrementing its display counter.
    ///
    /// The first call writes `1`; subsequent calls increment. Legacy `"true"`
    /// values (written before the counter migration) and any unparsable
    /// content are treated as `0`, so the next call resets to `1` — see
    /// [`hint_count`] for the rationale.
    ///
    /// [`hint_count`]: Self::hint_count
    pub fn mark_hint_shown(&self, name: &str) -> anyhow::Result<()> {
        let next = self.hint_count(name).saturating_add(1);
        self.set_config_value(&format!("worktrunk.hints.{name}"), &next.to_string())
    }

    /// Clear a hint so it will show again.
    ///
    /// Returns `true` if the hint was cleared, `false` if it didn't exist.
    /// Propagates actual git config errors (corrupt config, permission denied).
    pub fn clear_hint(&self, name: &str) -> anyhow::Result<bool> {
        self.unset_config_value(&format!("worktrunk.hints.{name}"))
    }

    /// List all hints that have been shown in this repo.
    ///
    /// Output is sorted alphabetically so hints render in a predictable
    /// user-facing order regardless of git's config file layout.
    pub fn list_shown_hints(&self) -> Vec<String> {
        let Ok(lock) = self.all_config() else {
            return Vec::new();
        };
        let guard = lock.read().unwrap();
        let mut hints: Vec<String> = guard
            .keys()
            .filter_map(|k| k.strip_prefix("worktrunk.hints.").map(String::from))
            .collect();
        hints.sort();
        hints
    }

    /// Clear all hints so they will show again.
    pub fn clear_all_hints(&self) -> anyhow::Result<usize> {
        let hints = self.list_shown_hints();
        let count = hints.len();
        for hint in hints {
            self.clear_hint(&hint)?;
        }
        Ok(count)
    }

    // =========================================================================
    // Default branch detection
    // =========================================================================

    /// Get the default branch name for the repository.
    ///
    /// **Network contract — this is the sole "look it up if missing" helper
    /// in worktrunk that is allowed to fall through to the wire.** The first
    /// call per repo may run `git ls-remote` (100 ms–2 s); the result is
    /// then persisted to `worktrunk.default-branch` and every subsequent
    /// call is a local cache hit. No other detection helper may add a
    /// similar fallback. See `AGENTS.md` → "Network Access" for the policy.
    ///
    /// Detection strategy:
    /// 1. Check worktrunk cache (`git config worktrunk.default-branch`)
    /// 2. Try primary remote's local cache (e.g., `origin/HEAD`)
    /// 3. Query remote (`git ls-remote`) — may take 100 ms–2 s (sole wire
    ///    fallback), bounded by `REMOTE_DETECTION_TIMEOUT`
    /// 4. Infer from local branches if no remote
    ///
    /// Detection results are cached to `worktrunk.default-branch` for future
    /// calls, except when step 3 timed out — see `RemoteDetection::TimedOut`.
    /// Result is also cached in the shared repo cache (shared across all
    /// worktrees), timeouts included: one invocation waits out the bound once,
    /// not once per caller.
    ///
    /// To minimize latency on the rare cold-clone case:
    /// - Defer calling this until after fast, local checks (see e497f0f for an example).
    /// - Consider passing the result as a parameter if needed multiple times.
    /// - For optional operations, provide a fallback (e.g., `.unwrap_or("main")`).
    ///
    /// Returns `None` if the default branch cannot be determined.
    pub fn default_branch(&self) -> Option<String> {
        self.cache
            .default_branch
            .get_or_init(|| {
                // Fast path: trust the persisted value without re-validating
                // that the branch still resolves locally. This avoids an
                // extra fork on every command, at the cost of surfacing a
                // clearer error downstream (see GitError::StaleDefaultBranch)
                // when the configured branch was deleted externally.
                let configured = self
                    .config_last("worktrunk.default-branch")
                    .ok()
                    .flatten()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                if let Some(branch) = configured {
                    return Some(branch);
                }

                // Detect: try remote, then local inference
                let remote = self.detect_from_remote();
                let persist = !matches!(remote, RemoteDetection::TimedOut);
                let detected = match remote {
                    RemoteDetection::Found(branch) => Some(branch),
                    RemoteDetection::Unavailable | RemoteDetection::TimedOut => self
                        .infer_default_branch_locally()
                        .inspect_err(|e| tracing::debug!(error = %e, "Local inference failed: {e}"))
                        .ok(),
                };

                // Cache detected result to git config for future runs
                if persist
                    && let Some(ref branch) = detected
                    && let Err(e) = self.set_config_value("worktrunk.default-branch", branch)
                {
                    tracing::debug!(error = %e, "Failed to persist default-branch cache: {e}");
                }

                detected
            })
            .clone()
    }

    /// Try to detect default branch from remote.
    fn detect_from_remote(&self) -> RemoteDetection {
        let Ok(remote) = self.primary_remote() else {
            return RemoteDetection::Unavailable;
        };

        // Try git's local cache for this remote (e.g., origin/HEAD)
        if let Ok(branch) = self.local_default_branch(&remote) {
            return RemoteDetection::Found(branch);
        }

        // Query remote directly (may be slow)
        match self.query_remote_default_branch(&remote) {
            Ok(branch) => RemoteDetection::Found(branch),
            Err(e) if timed_out(&e) => {
                tracing::debug!(
                    "Remote default-branch query exceeded {REMOTE_DETECTION_TIMEOUT:?}; \
                     falling back to local inference without caching it"
                );
                RemoteDetection::TimedOut
            }
            Err(e) => {
                tracing::debug!(error = %e, "Remote default-branch query failed: {e}");
                RemoteDetection::Unavailable
            }
        }
    }

    /// Resolve a target branch from an optional override
    ///
    /// If target is Some, expands special symbols ("@", "-", "^") via `expand_selector`.
    /// Otherwise, queries the default branch.
    /// This is a common pattern used throughout commands that accept an optional --target flag.
    ///
    /// Note: This does not validate that the target exists. Use `require_target_branch` or
    /// `require_target_ref` for validation before approval prompts.
    pub fn resolve_target_branch(&self, target: Option<&str>) -> anyhow::Result<String> {
        Ok(self.resolve_target_selector(target)?.token().to_string())
    }

    /// [`resolve_target_branch`](Self::resolve_target_branch), keeping the
    /// [`Selector`] rather than flattening it to the name.
    ///
    /// The `require_target_*` pair needs what the selector carries: whether the
    /// token is still one the user typed, which is what decides the path arm
    /// below. A default branch read from the cache is nobody's path, so the
    /// `None` target is a rewrite like any other.
    pub fn resolve_target_selector(&self, target: Option<&str>) -> anyhow::Result<Selector> {
        match target {
            Some(b) => self.expand_selector(b),
            None => self
                .default_branch()
                .map(Selector::rewritten_to)
                .ok_or_else(|| {
                    GitError::Other {
                        message: cformat!(
                            "Cannot determine default branch; specify the target explicitly, or to configure one, run <bold>wt config state default-branch set BRANCH</>"
                        ),
                    }
                    .into()
                }),
        }
    }

    /// The worktree a target names by path, when the target is one.
    ///
    /// The path arm of a merge or rebase target: `wt merge ../repo.main` names
    /// the same branch as `wt merge main`. Refs win, so this runs only once the
    /// caller's own ref lookup has failed, and only for a target the user typed
    /// — which [`Selector::names_a_path`] answers outright, where this used to
    /// infer it by checking whether expansion had changed the string.
    ///
    /// The worktree is returned whole rather than just its branch, so `None`
    /// means "nothing registered here" alone. A detached worktree — `Some` with
    /// no branch — is the case that makes the distinction load-bearing: it is
    /// reachable by path and by nothing else, so folding it into `None` would
    /// let a caller report a worktree `wt list` shows as absent.
    fn target_worktree_at_path(
        &self,
        selector: &Selector,
    ) -> anyhow::Result<Option<(PathBuf, Option<String>)>> {
        if !selector.names_a_path() {
            return Ok(None);
        }
        self.worktree_at_input_path(selector.token())
    }

    /// Resolve and validate a target that must be a branch.
    ///
    /// Use this for commands that update a branch ref (merge, push).
    /// Validates before approval prompts to avoid wasting user time.
    ///
    /// When `target` is `None` (resolving via the cached default branch)
    /// and the resolved branch doesn't exist, surfaces
    /// [`GitError::StaleDefaultBranch`] with cache-reset hints rather than
    /// the generic "branch not found" — the user didn't type that name,
    /// the persisted cache did.
    pub fn require_target_branch(&self, target: Option<&str>) -> anyhow::Result<String> {
        let selector = self.resolve_target_selector(target)?;
        let branch = selector.token().to_string();
        if !self.branch(&branch).exists()? {
            match self.target_worktree_at_path(&selector)? {
                Some((_, Some(from_path))) => return Ok(from_path),
                // A worktree is there, so the path resolved — it just has no
                // branch to be the target of a merge or a push.
                Some((path, None)) => {
                    return Err(GitError::DetachedHead {
                        action: Some(cformat!(
                            "use <bold>{}</> as a target",
                            format_path_for_display(&path)
                        )),
                        worktree: Some(path),
                    }
                    .into());
                }
                None => {}
            }
            if target.is_none() {
                return Err(self.uncached_default_branch_error(branch));
            }
            // Nothing is registered at the path, which is what this error
            // asserts; the arms above consumed both worktree cases. A target
            // is spelled in a wider vocabulary than a worktree selector, so
            // this stays here rather than routing through `resolve_selector`.
            if let Some(path) = self.path_selector_directory(&branch) {
                return Err(GitError::WorktreeNotFoundAtPath { path }.into());
            }
            return Err(GitError::BranchNotFound {
                // Offering `--create` for a name git rejects sends the user to
                // a command that fails; the argument was a path spelling,
                // whether or not a directory happens to sit at it.
                show_create_hint: super::is_valid_branch_name(&branch),
                branch,
                last_fetch_ago: None,
                pr_mr_platform: self.detect_ref_type(),
            }
            .into());
        }
        Ok(branch)
    }

    /// Resolve and validate a target that can be any commit-ish.
    ///
    /// Use this for commands that reference a commit (rebase, squash).
    /// Validates before approval prompts to avoid wasting user time.
    ///
    /// When `target` is `None` (resolving via the cached default branch)
    /// and the resolved reference doesn't exist, surfaces
    /// [`GitError::StaleDefaultBranch`] with cache-reset hints rather than
    /// the generic "reference not found".
    pub fn require_target_ref(&self, target: Option<&str>) -> anyhow::Result<String> {
        let selector = self.resolve_target_selector(target)?;
        let reference = selector.token().to_string();
        if !self.ref_exists(&reference)? {
            if let Some((_, Some(from_path))) = self.target_worktree_at_path(&selector)? {
                return Ok(from_path);
            }
            // No path claim here: a commit-ish is spelled in a wider vocabulary
            // than a worktree selector, and `ReferenceNotFound` names all of it.
            if target.is_none() {
                return Err(self.uncached_default_branch_error(reference));
            }
            return Err(GitError::ReferenceNotFound {
                reference,
                flag: None,
            }
            .into());
        }
        Ok(reference)
    }

    /// The error for a default branch that came from the cache rather than the
    /// user, and then didn't resolve.
    ///
    /// The one part of `require_target_branch` and `require_target_ref` that is
    /// identical rather than merely parallel: the rest of those two differ in
    /// their existence predicate, their extra arms, and their final error, and
    /// forcing them together would cost more in parameters than the duplication
    /// does.
    fn uncached_default_branch_error(&self, branch: String) -> anyhow::Error {
        if self.is_unborn_branch(&branch) {
            // No cache-reset hint: the cached name is right, the branch just
            // has no commits yet.
            return GitError::UnbornDefaultBranch { branch }.into();
        }
        GitError::StaleDefaultBranch { branch }.into()
    }

    /// The cache-aware error for a `target` that failed to resolve, when that
    /// target is the cached default branch and its ref is missing.
    ///
    /// Integration checks (`wt remove`'s branch deletion, `wt step prune`)
    /// take the default branch as given rather than through
    /// `require_target_*`, so without this translation a renamed default
    /// branch surfaces as git's bare `Needed a single revision`. Returns
    /// `None` when `target` isn't the default branch or the ref does exist,
    /// leaving the caller's own error in place.
    pub fn missing_default_branch_error(&self, target: &str) -> Option<anyhow::Error> {
        if self.default_branch().as_deref() != Some(target) || self.ref_exists(target).ok()? {
            return None;
        }
        Some(self.uncached_default_branch_error(target.to_string()))
    }

    /// True when `branch` is checked out as an unborn HEAD (no commits yet)
    /// in some worktree — e.g. a freshly `git init`'d repo before its first
    /// commit. Such a branch has no `refs/heads/<branch>` ref, so the
    /// `require_target_*` existence checks fail even though the cached
    /// default branch is correct. Used to surface
    /// [`GitError::UnbornDefaultBranch`] (no cache-reset hint) instead of
    /// [`GitError::StaleDefaultBranch`] (which would wrongly suggest the
    /// cache is bad).
    fn is_unborn_branch(&self, branch: &str) -> bool {
        self.list_worktrees().is_ok_and(|worktrees| {
            worktrees
                .iter()
                .any(|wt| wt.branch.as_deref() == Some(branch) && !wt.has_commits())
        })
    }

    /// Infer the default branch locally (without remote).
    ///
    /// Uses local heuristics when no remote is available:
    /// 1. If only one local branch exists, use it
    /// 2. Check symbolic-ref HEAD (authoritative for bare repos, works before first commit)
    /// 3. Check user's git config init.defaultBranch (if branch exists)
    /// 4. Look for common branch names (main, master, develop, trunk)
    /// 5. Fail if none of the above work
    fn infer_default_branch_locally(&self) -> anyhow::Result<String> {
        // 1. If there's only one local branch, use it
        let branches = self.all_branches()?;
        if branches.len() == 1 {
            return Ok(branches[0].clone());
        }

        // 2. Check symbolic-ref HEAD - authoritative for bare repos and empty repos
        // - Bare repo directory: HEAD always points to the default branch
        // - Empty repos: No branches exist yet, but HEAD tells us the intended default
        // - Linked worktrees: HEAD points to CURRENT branch, so skip this heuristic
        // - Normal repos: HEAD points to CURRENT branch, so skip this heuristic
        let is_bare = self.is_bare()?;
        let in_linked_worktree = self.current_worktree().is_linked()?;
        if ((is_bare && !in_linked_worktree) || branches.is_empty())
            && let Ok(head_ref) = self.run_command(&["symbolic-ref", "HEAD"])
            && let Some(branch) = head_ref.trim().strip_prefix("refs/heads/")
        {
            return Ok(branch.to_string());
        }

        // 3. Check git config init.defaultBranch (if branch exists)
        if let Ok(Some(default)) = self.config_last("init.defaultBranch") {
            let branch = default.trim().to_string();
            if !branch.is_empty() && branches.contains(&branch) {
                return Ok(branch);
            }
        }

        // 4. Look for common branch names
        for name in ["main", "master", "develop", "trunk"] {
            if branches.contains(&name.to_string()) {
                return Ok(name.to_string());
            }
        }

        // 5. Give up — can't infer
        Err(GitError::Other {
            message:
                "Could not infer default branch. Please specify target branch explicitly or set up a remote."
                    .into(),
        }
        .into())
    }

    // Private helpers for default_branch detection

    fn local_default_branch(&self, remote: &str) -> anyhow::Result<String> {
        let stdout = self.run_command(&[
            "rev-parse",
            "--abbrev-ref",
            "--verify",
            &format!("refs/remotes/{remote}/HEAD"),
        ])?;
        DefaultBranchName::from_local(remote, &stdout).map(DefaultBranchName::into_string)
    }

    pub(super) fn query_remote_default_branch(&self, remote: &str) -> anyhow::Result<String> {
        let stdout = self.run_command_bounded(
            &["ls-remote", "--symref", "--", remote, "HEAD"],
            Some(REMOTE_DETECTION_TIMEOUT),
        )?;
        DefaultBranchName::from_remote(&stdout).map(DefaultBranchName::into_string)
    }

    /// Set the default branch manually.
    ///
    /// This sets worktrunk's cache (`worktrunk.default-branch`). Use `clear` then
    /// `get` to re-detect from remote.
    pub fn set_default_branch(&self, branch: &str) -> anyhow::Result<()> {
        self.set_config_value("worktrunk.default-branch", branch)
    }

    /// Clear the default branch cache.
    ///
    /// Clears worktrunk's cache (`worktrunk.default-branch`). The next call to
    /// `default_branch()` will re-detect (using git's cache or querying remote).
    ///
    /// Returns `true` if cache was cleared, `false` if no cache existed.
    /// Propagates actual git config errors (corrupt config, permission denied).
    pub fn clear_default_branch_cache(&self) -> anyhow::Result<bool> {
        self.unset_config_value("worktrunk.default-branch")
    }

    /// Read the persisted default-branch cache without detecting or writing.
    ///
    /// Unlike `default_branch()`, this never falls through to detection
    /// (`origin/HEAD`, `git ls-remote`, local inference) and never persists a
    /// result. It reports only what is currently stored in
    /// `worktrunk.default-branch`, so state-inspection commands
    /// (`wt config state`) can display the cache without the act of inspecting
    /// it repopulating the very value being cleared.
    ///
    /// Returns `None` when nothing is cached.
    pub fn cached_default_branch(&self) -> Option<String> {
        self.config_value("worktrunk.default-branch")
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// Read the primary remote's locally-cached HEAD without touching the
    /// network, as `(remote_name, branch)` — the branch `<remote>/HEAD`
    /// resolves to (e.g. `("origin", "main")`).
    ///
    /// Unlike [`default_branch`](Self::default_branch), this never queries the
    /// remote (`git ls-remote`), never infers from local branches, and never
    /// persists a result: it reports only git's own `<remote>/HEAD` symref.
    /// Returns `None` when there is no primary remote or its HEAD is not set
    /// locally (e.g. `git remote set-head` was never run).
    ///
    /// State inspection (`wt config state`) uses this to flag when the
    /// persisted `worktrunk.default-branch` cache has drifted from
    /// `origin/HEAD` — e.g. after a default-branch rename followed by
    /// `git remote set-head origin -a`, which the fast-path cache in
    /// `default_branch()` won't otherwise notice.
    pub fn remote_head(&self) -> Option<(String, String)> {
        let remote = self.primary_remote().ok()?;
        let branch = self.local_default_branch(&remote).ok()?;
        Some((remote, branch))
    }

    // =========================================================================
    // Project config
    // =========================================================================

    /// Return the path for the project config file.
    ///
    /// If `WORKTRUNK_PROJECT_CONFIG_PATH` is set, returns that path (used for
    /// test isolation so the spawned `wt` does not pick up this repo's
    /// `.config/wt.toml`). An empty value means no project config. A relative
    /// value resolves against the same worktree root the default
    /// `.config/wt.toml` is anchored to — never the process cwd, which would
    /// make the override silently depend on the invocation directory — and
    /// errors when no worktree root exists to anchor it. A missing file at the
    /// resulting path still resolves to `Ok(None)` via `ProjectConfig::load`,
    /// matching the no-config case.
    ///
    /// Without the override, the file the user-config `project-config`
    /// template names comes first: when it exists, it is the project config
    /// for every worktree, and `.config/wt.toml` is not read. The two files
    /// are never merged.
    ///
    /// Otherwise, uses the current worktree when inside one (both
    /// normal and bare repos). For bare repos at the bare root (outside any
    /// worktree), falls back to the primary worktree. When the default branch
    /// is checked out in no worktree (so `primary_worktree()` is `None`),
    /// there is no on-disk path to return here — `ProjectConfig::load` reads
    /// the committed default-branch config from the object store via
    /// [`default_branch_project_config_content`](Self::default_branch_project_config_content)
    /// so project config (and every project hook) isn't silently dropped while
    /// the primary is parked on another branch (#3461). That fallback is for
    /// the no-override case only: an override always names the config source
    /// outright.
    ///
    /// "The current worktree" is whatever this `Repository` was rooted at, so
    /// the answer to "which `.config/wt.toml` does a hook read" is decided by
    /// the caller's choice of root. That policy — which worktree each hook type
    /// is resolved against — is the spec in the `commands::hooks` module docs
    /// (`src/commands/hooks.rs`).
    pub fn project_config_path(&self) -> anyhow::Result<Option<PathBuf>> {
        let override_path = std::env::var_os("WORKTRUNK_PROJECT_CONFIG_PATH").map(PathBuf::from);
        if let Some(path) = &override_path {
            if path.as_os_str().is_empty() {
                // An empty override means no project config, matching a
                // missing file at the override path.
                return Ok(None);
            }
            if path.is_absolute() {
                return Ok(Some(path.clone()));
            }
            // Windows-only forms that are neither absolute nor purely
            // relative — drive-relative (`C:cfg`) or rooted without a drive
            // (`\cfg`, `/tmp/x`) — would resolve against the process drive or
            // replace the anchor under `Path::join`; reject them rather than
            // silently keep the cwd dependence this resolution exists to
            // eliminate.
            #[cfg(windows)]
            if path.has_root()
                || matches!(
                    path.components().next(),
                    Some(std::path::Component::Prefix(_))
                )
            {
                anyhow::bail!(
                    "WORKTRUNK_PROJECT_CONFIG_PATH ({}) is neither fully absolute nor relative; use an absolute path including the drive",
                    path.display()
                );
            }
        }

        // Batched rev-parse: asks `--is-inside-work-tree` and also pre-warms
        // the worktree root / git-dir / branch caches, sparing three later
        // forks on the typical alias path.
        let info = self.current_worktree().prewarm_info().unwrap_or_default();

        // Inside a worktree — use it (normal repo or linked worktree in bare
        // repo; `root` is `Some` iff the batch saw us inside a work tree). At
        // the bare root, fall back to the primary worktree (the one holding
        // the default branch); when the default branch is checked out in no
        // worktree, there is no root and no on-disk path — `ProjectConfig::load`
        // then reads the committed default-branch config from the object store
        // via `default_branch_project_config_content` (#3461).
        let root = match info.root {
            Some(root) => Some(root),
            None if self.is_bare().unwrap_or(false) => self.primary_worktree()?,
            None => None,
        };

        let Some(relative) = override_path else {
            if let Some(path) = self.user_config().project_config_path(self)?
                && path.is_file()
            {
                return Ok(Some(path));
            }
            return Ok(root.map(|root| root.join(".config").join("wt.toml")));
        };
        let Some(root) = root else {
            anyhow::bail!(
                "WORKTRUNK_PROJECT_CONFIG_PATH is relative ({}) but there is no worktree root to resolve it against; use an absolute path",
                relative.display()
            );
        };
        Ok(Some(root.join(relative)))
    }

    /// Content of the default branch's committed `.config/wt.toml`, read from
    /// the object store via `git show`, for the one state where the on-disk
    /// path can't supply it: a bare repo whose default branch is checked out in
    /// no worktree.
    ///
    /// In a bare layout the primary worktree normally holds the default branch,
    /// so its on-disk `.config/wt.toml` *is* the default branch's project
    /// config and [`project_config_path`](Self::project_config_path) resolves
    /// it directly. When the primary worktree is transiently parked on another
    /// branch (a common agent-driven workflow), no worktree exposes the default
    /// branch's config on disk; returning nothing there would silently drop the
    /// entire project config and every project hook (#3461). Reading the
    /// committed copy from the object store restores it without depending on
    /// which branch is checked out where — and, unlike scanning worktrees for
    /// any `.config/wt.toml`, always reads the *default branch's* config rather
    /// than whatever branch a worktree happens to be parked on.
    ///
    /// Returns `None` cheaply — before touching the object store — for every
    /// other repo shape (non-bare repos, and bare repos whose default branch is
    /// checked out somewhere), so the common load path never pays for the extra
    /// `git show`. Also returns `None` when the default branch ships no project
    /// config (`git show` exits non-zero for a path absent from the tree),
    /// matching the no-config case.
    ///
    /// This is a best-effort resolver: the `is_bare` / `primary_worktree`
    /// checks re-run calls that `project_config_path` already made
    /// successfully on this path, and a `git show` failure degrades to "no
    /// project config" (no hooks) rather than surfacing — the same
    /// error-swallowing shape `alias.rs` uses for config resolution, and safe
    /// because the fallback only ever adds hooks, never risks data.
    ///
    /// The read resolves the default branch **by name**
    /// (`<default-branch>:.config/wt.toml`), not via `HEAD`. `git show` resolves
    /// `HEAD` against the invocation cwd's per-worktree HEAD, and this runs with
    /// `discovery_path` as cwd — a linked worktree parked on some other branch
    /// when `wt` is invoked from inside one (the common agent case). Reading
    /// `HEAD` there would read that worktree's branch, dropping or mis-sourcing
    /// the default branch's config; an absolute branch ref is cwd-independent.
    /// The returned `PathBuf` is a display-only label of the form
    /// `<default-branch>:.config/wt.toml` — a git revision spec, not a
    /// filesystem path. Nothing is read from or written to it; it only
    /// annotates diagnostics (e.g. a parse error) with the object-store source.
    pub fn default_branch_project_config_content(&self) -> Option<(String, PathBuf)> {
        // An explicit WORKTRUNK_PROJECT_CONFIG_PATH override names the config
        // source outright — an empty value or a missing file at the override
        // path means no project config — so the committed fallback must not
        // supersede it (the override exists for test isolation, where reading
        // the repo's own committed config is exactly the leak being prevented).
        if std::env::var_os("WORKTRUNK_PROJECT_CONFIG_PATH").is_some() {
            return None;
        }
        if !self.is_bare().unwrap_or(false) {
            return None;
        }
        // Only the "default branch checked out nowhere" state needs this; when
        // the default branch is checked out somewhere, its on-disk path already
        // resolved (and stays authoritative — e.g. a deletion there wins).
        if self.primary_worktree().ok().flatten().is_some() {
            return None;
        }

        let spec = format!("{}:.config/wt.toml", self.default_branch()?);
        match self.run_command_output(&["show", "--end-of-options", &spec]) {
            Ok(output) if output.status.success() => Some((
                String::from_utf8_lossy(&output.stdout).into_owned(),
                PathBuf::from(&spec),
            )),
            // A non-zero exit (typically 128, path absent from the tree) or a
            // rare spawn failure: treat as "no project config", the same result
            // as an absent file on disk.
            _ => None,
        }
    }

    /// Load the project configuration (.config/wt.toml) if it exists.
    ///
    /// Result is cached in the repository's shared cache (same for all clones).
    /// Returns `None` if not in a worktree or if no config file exists.
    ///
    /// Returns an owned clone — use [`project_config`](Self::project_config)
    /// when a borrow suffices, to avoid the clone.
    pub fn load_project_config(&self) -> anyhow::Result<Option<ProjectConfig>> {
        Ok(self.project_config()?.cloned())
    }

    /// Borrow the cached project configuration.
    ///
    /// Same caching semantics as [`load_project_config`](Self::load_project_config),
    /// but returns a reference into the cache. Mirrors
    /// [`user_config`](Self::user_config) so callers that consume both can
    /// pull them through the same borrow-from-cache shape.
    ///
    /// Unlike `user_config`, this does **not** participate in
    /// [`Repository::prewarm`] — `.config/wt.toml` lives inside the
    /// worktree, so the read can't fire until git discovery finishes.
    /// Callers pay a few-tens-of-µs sequential file read on first access,
    /// and deprecation warnings (if any) emit on that first call.
    ///
    /// User and project configs are kept distinct rather than merged
    /// because downstream consumers (alias loading, hook resolution,
    /// approval policy) apply per-source rules.
    pub fn project_config(&self) -> anyhow::Result<Option<&ProjectConfig>> {
        self.cache
            .project_config
            .get_or_try_init(|| match self.current_worktree().root() {
                Ok(_) => ProjectConfig::load(self, true).context("Failed to load project config"),
                Err(_) => Ok(None), // Not in a worktree, no project config
            })
            .map(Option::as_ref)
    }

    /// Report an unloadable project config as a warning instead of an error.
    ///
    /// Every command that *runs* project config — `wt switch`, `wt merge`,
    /// `wt hook` — fails hard on a `.config/wt.toml` that doesn't parse:
    /// acting on a half-read hook list is worse than stopping. `wt list` only
    /// decorates with it (`[list] url`, `[forge] platform`, both reached
    /// through accessors that already degrade to `None`), so the file would
    /// otherwise leave no trace at all on the command people run most, and a
    /// broken config could sit there indefinitely.
    ///
    /// The warning is the one the user-config layer already emits for the
    /// same condition (`▲ User config @ … failed to parse, skipping`), through
    /// the shared `emit_config_load_warning`. A failure with no file/parse
    /// split to render — an unreadable file, a path that can't be resolved —
    /// warns with its own message instead.
    pub fn warn_if_project_config_unloadable(&self) {
        let Err(err) = self.project_config() else {
            return;
        };
        match err
            .chain()
            .find_map(|cause| cause.downcast_ref::<LoadError>())
        {
            Some(load_error) => super::emit_config_load_warning(load_error),
            None => crate::styling::eprintln!(
                "{}",
                crate::styling::warning_message(format!("{}, skipping", err.root_cause()))
            ),
        }
    }
}

/// The worktree `wt switch` last left, as stored in
/// [`Repository::switch_history_path`].
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct SwitchHistory {
    /// `None` for a detached worktree, or a branch set without a switch.
    branch: Option<String>,
    /// `None` when the branch was set outright rather than recorded by a switch.
    path: Option<String>,
}

impl SwitchHistory {
    fn branch(&self) -> Option<&str> {
        self.branch.as_deref().filter(|b| !b.is_empty())
    }
}

/// Split a `worktrunk.state.<branch>.vars.<key>` config key into `(branch, key)`.
///
/// Uses `rsplit_once`: var keys cannot contain dots (validated by
/// `validate_vars_key`), so the last `.vars.` is always the real separator.
/// `split_once` would misparse branch names containing `.vars.`.
fn parse_vars_config_key(config_key: &str) -> Option<(&str, &str)> {
    config_key
        .strip_prefix("worktrunk.state.")?
        .rsplit_once(".vars.")
}

/// Split a `branch.<name>.<key>` config key into `(branch, key)`.
///
/// Uses `rsplit_once`: git config variable names cannot contain dots, so the
/// last `.` always separates the branch subsection (which may itself contain
/// dots or slashes, e.g. `feature.foo`, `feature/bar`) from the variable name.
/// Git's own section-level branch settings have no subsection and so flatten to
/// two segments (`branch.sort`, `branch.autoSetupMerge`); after stripping the
/// prefix they hold no `.`, so `rsplit_once` yields `None` and they're skipped.
fn parse_branch_config_key(config_key: &str) -> Option<(&str, &str)> {
    config_key.strip_prefix("branch.")?.rsplit_once('.')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestRepo;

    #[test]
    fn test_switch_history_leaves_shared_config_alone() {
        // Parallel worktrees contend for `config.lock`; recording history must
        // neither take it nor change the shared config.
        let test = TestRepo::with_initial_commit();
        let path = test.root_path().to_path_buf();
        let first = Repository::at(test.root_path()).unwrap();
        let config = first.git_common_dir().join("config");
        let before = std::fs::read(&config).unwrap();
        let lock = first.git_common_dir().join("config.lock");
        std::fs::write(&lock, "").unwrap();

        first.record_switch_source(&path, Some("main")).unwrap();
        // Another process reads what this one recorded.
        let second = Repository::at(test.root_path()).unwrap();
        assert_eq!(second.switch_previous().as_deref(), Some("main"));
        let (_, branch) = second.switch_previous_worktree().unwrap().unwrap();
        assert_eq!(branch.as_deref(), Some("main"));

        // A detached source records no branch.
        second.record_switch_source(&path, None).unwrap();
        assert_eq!(first.switch_previous(), None);

        assert!(first.clear_switch_previous().unwrap());
        assert!(!first.clear_switch_previous().unwrap());

        std::fs::remove_file(&lock).unwrap();
        assert_eq!(std::fs::read(&config).unwrap(), before);
    }

    #[test]
    fn test_clear_switch_previous_drops_legacy_config_keys() {
        // Keys an older wt left in the shared config are removed by a clear,
        // and count as something cleared.
        let test = TestRepo::with_initial_commit();
        test.run_git(&["config", "worktrunk.history", "old"]);
        test.run_git(&["config", "worktrunk.history-path", "/old"]);
        let repo = Repository::at(test.root_path()).unwrap();
        assert!(repo.clear_switch_previous().unwrap());
        let fresh = Repository::at(test.root_path()).unwrap();
        assert_eq!(fresh.config_value("worktrunk.history").unwrap(), None);
        assert_eq!(fresh.config_value("worktrunk.history-path").unwrap(), None);
        assert!(!fresh.clear_switch_previous().unwrap());
    }

    #[test]
    fn test_switch_history_io_errors_surface() {
        // A directory where the history file belongs can be neither read nor
        // removed; both report the failure instead of treating it as empty.
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        std::fs::create_dir_all(repo.switch_history_path()).unwrap();
        assert!(repo.switch_previous_worktree().is_err());
        assert_eq!(repo.switch_previous(), None);
        assert!(
            repo.clear_switch_previous()
                .unwrap_err()
                .to_string()
                .contains("Failed to remove")
        );
    }

    #[test]
    fn test_config_regexp_entries_no_match_returns_empty() {
        // Exit 1 from git config --get-regexp means "no keys matched" — must
        // surface as an empty list rather than an error so callers don't conflate
        // no-matches with real config failures.
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        let entries = repo
            .config_regexp_entries(r"^worktrunk\.state\..+\.marker$")
            .unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn test_config_regexp_entries_failure_is_command_error() {
        // A real failure (invalid pattern, exit 6) must surface as a typed
        // `CommandError` — unlike exit 1, which means "no keys matched".
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        let err = repo.config_regexp_entries("(").unwrap_err();
        let cmd_err = CommandError::find_in(&err).expect("error should carry a CommandError");
        assert_eq!(cmd_err.command_string(), "git config --null --get-regexp (");
    }

    #[test]
    fn test_unset_config_failure_is_command_error() {
        // A real failure (invalid key, exit 1) must surface as a typed
        // `CommandError` — unlike exit 5, which means "key didn't exist".
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        let err = repo.unset_config("inva lid.key").unwrap_err();
        let cmd_err = CommandError::find_in(&err).expect("error should carry a CommandError");
        assert_eq!(
            cmd_err.command_string(),
            "git config --unset-all inva lid.key"
        );
    }

    #[test]
    fn test_unset_config_clears_all_values_and_cache() {
        let test = TestRepo::with_initial_commit();
        let key = "worktrunk.state.main.vars.example";
        for value in ["first", "second"] {
            let output = test
                .git_command()
                .args(["config", "--add", key, value])
                .run()
                .unwrap();
            assert!(output.status.success());
        }
        let repo = Repository::at(test.root_path()).unwrap();
        // Populate the bulk cache before clearing, so both cached and fresh
        // reads must agree with what was removed from disk.
        assert_eq!(repo.config_value(key).unwrap().as_deref(), Some("second"));
        assert!(repo.unset_config(key).unwrap());
        assert_eq!(repo.config_value(key).unwrap(), None);
        let fresh = Repository::at(test.root_path()).unwrap();
        assert_eq!(fresh.config_value(key).unwrap(), None);
        assert!(!repo.unset_config(key).unwrap());
    }

    #[test]
    fn test_config_read_failure_is_command_error() {
        // Corrupting the config after the repository is open (the bulk map
        // populates lazily) makes `git config --list -z` fail — the failure
        // must surface as a typed `CommandError`.
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        std::fs::write(test.root_path().join(".git/config"), "[bad\n").unwrap();

        let err = repo.config_value("user.name").unwrap_err();
        let cmd_err = CommandError::find_in(&err).expect("error should carry a CommandError");
        assert_eq!(cmd_err.command_string(), "git config --list -z");
    }

    #[test]
    fn test_config_regexp_entries_returns_matches() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        repo.set_config("worktrunk.state.feature.marker", r#"{"marker":"wip"}"#)
            .unwrap();
        repo.set_config("worktrunk.state.bugfix.marker", r#"{"marker":"fix"}"#)
            .unwrap();

        let entries = repo
            .config_regexp_entries(r"^worktrunk\.state\..+\.marker$")
            .unwrap();
        assert!(entries.contains(&(
            "worktrunk.state.feature.marker".to_string(),
            r#"{"marker":"wip"}"#.to_string()
        )));
        assert!(entries.contains(&(
            "worktrunk.state.bugfix.marker".to_string(),
            r#"{"marker":"fix"}"#.to_string()
        )));
    }

    /// `mark_hint_shown` writes 1 on first call and increments on each
    /// subsequent call. `hint_count` returns 0 for missing keys and the
    /// current count otherwise; `clear_hint` resets the counter back to 0.
    #[test]
    fn test_hint_count_increments_and_clears() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        // Missing key -> 0, and "shown" predicate is false.
        assert_eq!(repo.hint_count("escalating"), 0);
        assert!(!repo.has_shown_hint("escalating"));

        // First mark records 1.
        repo.mark_hint_shown("escalating").unwrap();
        assert_eq!(repo.hint_count("escalating"), 1);
        assert!(repo.has_shown_hint("escalating"));

        // Subsequent marks increment.
        repo.mark_hint_shown("escalating").unwrap();
        assert_eq!(repo.hint_count("escalating"), 2);
        repo.mark_hint_shown("escalating").unwrap();
        assert_eq!(repo.hint_count("escalating"), 3);

        // Clearing resets the counter (no `(--unset)` survivors poisoning future reads).
        assert!(repo.clear_hint("escalating").unwrap());
        assert_eq!(repo.hint_count("escalating"), 0);
        assert!(!repo.has_shown_hint("escalating"));
    }

    /// Legacy `worktrunk.hints.<name> = "true"` values (written before the
    /// counter migration) parse as 0, so `mark_hint_shown` resets them to 1.
    /// This is the documented migration choice — a legacy user starts their
    /// counter from zero, but `has_shown_hint` continues to report `true` so
    /// any "first-time only" branches still treat them as having seen it.
    #[test]
    fn test_hint_count_legacy_true_resets_to_one() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        // Simulate a pre-migration repo by writing the literal "true" value.
        repo.set_config("worktrunk.hints.legacy", "true").unwrap();
        assert!(repo.has_shown_hint("legacy"));
        assert_eq!(repo.hint_count("legacy"), 0);

        // Next mark normalises to 1 (not 2 — legacy "shown once" is dropped).
        repo.mark_hint_shown("legacy").unwrap();
        assert_eq!(repo.hint_count("legacy"), 1);

        // From there, normal increment behaviour resumes.
        repo.mark_hint_shown("legacy").unwrap();
        assert_eq!(repo.hint_count("legacy"), 2);
    }

    /// The snapshot read must parse the same entries as the subprocess read,
    /// including multiline values and branch names containing `.vars.`.
    #[test]
    fn test_all_vars_from_snapshot_matches_subprocess_read() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        repo.set_config("worktrunk.state.feature.vars.ticket", "JIRA-1")
            .unwrap();
        repo.set_config("worktrunk.state.feature.vars.note", "a note\ncontinued")
            .unwrap();
        repo.set_config("worktrunk.state.weird.vars.branch.vars.key", "v")
            .unwrap();

        let snapshot = repo.all_vars_from_snapshot().unwrap();
        assert_eq!(snapshot, repo.all_vars_entries());
        assert_eq!(snapshot["feature"]["ticket"], "JIRA-1");
        assert_eq!(snapshot["feature"]["note"], "a note\ncontinued");
        assert_eq!(snapshot["weird.vars.branch"]["key"], "v");
    }

    /// A branch's vars exclude those of a branch whose name extends it with
    /// `.vars.<x>`: `worktrunk.state.weird.vars.branch.vars.key` belongs to
    /// `weird.vars.branch`, though it also starts with `weird`'s vars prefix.
    #[test]
    fn test_vars_entries_excludes_extended_branch_names() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        repo.set_config("worktrunk.state.weird.vars.own", "1")
            .unwrap();
        repo.set_config("worktrunk.state.weird.vars.branch.vars.key", "v")
            .unwrap();

        let weird = repo.vars_entries("weird");
        assert_eq!(weird.len(), 1, "{weird:?}");
        assert_eq!(weird["own"], "1");
        assert_eq!(repo.vars_entries("weird.vars.branch")["key"], "v");
    }

    /// The branch-config snapshot read parses `branch.<name>.*` keys, including
    /// branch names containing dots or slashes, lowercases the variable name as
    /// git does, and skips git's own section-level branch settings
    /// (`branch.sort`), which have no subsection.
    #[test]
    fn test_all_branch_config_from_snapshot() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        repo.set_config("branch.feature.jira", "PROJ-1").unwrap();
        repo.set_config("branch.feature.foo.jira", "PROJ-2")
            .unwrap();
        repo.set_config("branch.feature/bar.jira", "PROJ-3")
            .unwrap();
        // Git lowercases variable names; a mixed-case key reads back lowered.
        repo.set_config("branch.feature.nvciShelf", "64645277")
            .unwrap();
        // A section-level branch setting has no subsection — must be skipped.
        repo.set_config("branch.sort", "-committerdate").unwrap();

        let snapshot = repo.all_branch_config_from_snapshot().unwrap();
        assert_eq!(snapshot["feature"]["jira"], "PROJ-1");
        assert_eq!(snapshot["feature"]["nvcishelf"], "64645277");
        // Dotted and slashed branch names keep their full subsection.
        assert_eq!(snapshot["feature.foo"]["jira"], "PROJ-2");
        assert_eq!(snapshot["feature/bar"]["jira"], "PROJ-3");
        // `branch.sort` is git's own key, not a per-branch entry.
        assert!(!snapshot.contains_key("sort"));
    }

    /// Counts traced `cmd_completed` records matching `cmd_prefix` on this
    /// thread and calls `on_fail` synchronously after each failed one.
    #[cfg(feature = "cli")]
    fn trace_config_spawns<T>(
        cmd_prefix: &'static str,
        on_fail: impl Fn() + Send + Sync + 'static,
        f: impl FnOnce() -> T,
    ) -> (T, usize) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tracing::field::{Field, Visit};
        use tracing_subscriber::layer::{Context, SubscriberExt};
        use tracing_subscriber::{Layer, Registry};

        struct Observer {
            cmd_prefix: &'static str,
            count: Arc<AtomicUsize>,
            on_fail: Box<dyn Fn() + Send + Sync>,
        }
        impl<S: tracing::Subscriber> Layer<S> for Observer {
            fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
                if event.metadata().target() != crate::trace::WT_TRACE_TARGET {
                    return;
                }
                struct Record<'a>(&'a str, bool, Option<bool>);
                impl Visit for Record<'_> {
                    fn record_str(&mut self, field: &Field, value: &str) {
                        if field.name() == "cmd" && value.starts_with(self.0) {
                            self.1 = true;
                        }
                    }
                    fn record_bool(&mut self, field: &Field, value: bool) {
                        if field.name() == "ok" {
                            self.2 = Some(value);
                        }
                    }
                    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
                }
                let mut rec = Record(self.cmd_prefix, false, None);
                event.record(&mut rec);
                if rec.1 {
                    self.count.fetch_add(1, Ordering::Relaxed);
                    if rec.2 == Some(false) {
                        (self.on_fail)();
                    }
                }
            }
        }

        // Keep at least two live dispatchers so tracing-core resolves the
        // `cmd_completed` callsite against all dispatchers instead of caching
        // another thread's `Interest::never`.
        let _pin = tracing::Dispatch::new(Registry::default());
        let count = Arc::new(AtomicUsize::new(0));
        let subscriber = Registry::default().with(Observer {
            cmd_prefix,
            count: count.clone(),
            on_fail: Box::new(on_fail),
        });
        let result = tracing::subscriber::with_default(subscriber, f);
        (result, count.load(Ordering::Relaxed))
    }

    /// A `config.lock` that stays held ends the wait once the budget elapses
    /// and returns git's failure.
    #[test]
    fn config_write_gives_up_on_a_held_lock() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();
        test.run_git(&["config", "core.configLockTimeout", "0"]);
        let lock = repo.git_common_dir().join("config.lock");
        std::fs::write(&lock, "").unwrap();

        let budget = Duration::from_millis(100);
        let start = Instant::now();
        let output = repo
            .write_config_within(&["config", "worktrunk.test", "value"], budget)
            .unwrap();
        std::fs::remove_file(&lock).unwrap();

        assert!(start.elapsed() >= budget);
        assert!(
            matches!(output.status.code(), Some(255 | -1)),
            "expected lock failure exit code, got {:?}",
            output.status
        );
    }

    /// `remove_branch_config` shares `write_config`, so a concurrent
    /// `config.lock` does not leave behind stale `branch.<name>` sections.
    #[cfg(feature = "cli")]
    #[test]
    fn remove_branch_config_waits_for_config_lock() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&["config", "core.configLockTimeout", "0"]);
        test.run_git(&["config", "branch.doomed.remote", "origin"]);
        let repo = Repository::at(test.root_path()).unwrap();
        // Warm `all_config` before holding the lock so `clear_branch_marker`
        // reads memory and only `--remove-section` spawns `git config`.
        assert_eq!(
            repo.config_value("branch.doomed.remote")
                .unwrap()
                .as_deref(),
            Some("origin")
        );
        let lock = repo.git_common_dir().join("config.lock");
        std::fs::write(&lock, "").unwrap();

        let lock_to_release = lock.clone();
        let (_, spawns) = trace_config_spawns(
            "git config --remove-section branch.doomed",
            move || {
                let _ = std::fs::remove_file(&lock_to_release);
            },
            || repo.remove_branch_config("doomed"),
        );

        assert_eq!(spawns, 2);
        let fresh = Repository::at(test.root_path()).unwrap();
        assert_eq!(fresh.config_value("branch.doomed.remote").unwrap(), None);
    }

    /// A read-only `.git` directory causes git to exit 255 just like a held
    /// lock. `write_config` checks directory writability once on the first
    /// failure and returns after a single spawn instead of waiting out the 1 s
    /// budget.
    #[cfg(all(unix, feature = "cli"))]
    #[test]
    fn config_write_fails_fast_on_read_only_git_dir() {
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;

        struct WritableOnDrop(PathBuf);
        impl Drop for WritableOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        let test = TestRepo::with_initial_commit();
        test.run_git(&["config", "core.configLockTimeout", "0"]);
        let repo = Repository::at(test.root_path()).unwrap();
        let git_dir = repo.git_common_dir().to_path_buf();

        std::fs::set_permissions(&git_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let restore_git = WritableOnDrop(git_dir.clone());
        // Skip if running as root: euid 0 ignores DAC mode bits.
        let probe = git_dir.join("wt-write-probe");
        if std::fs::write(&probe, "").is_ok() {
            let _ = std::fs::remove_file(&probe);
            return;
        }

        let (result, spawns) = trace_config_spawns(
            "git config worktrunk.test",
            || {},
            || repo.set_config("worktrunk.test", "value"),
        );
        let err = result.unwrap_err();
        assert_eq!(spawns, 1, "read-only .git should fail fast in one spawn");
        assert_eq!(
            CommandError::find_in(&err).and_then(|e| e.exit_code),
            Some(255),
            "{err:?}"
        );
        drop(restore_git);

        // `GIT_CONFIG` overrides and symlinked `.git/config` files check the
        // target's parent directory rather than `.git`.
        let ro_dir = test.root_path().join("ro-config-dir");
        std::fs::create_dir(&ro_dir).unwrap();
        let real_config = ro_dir.join("real-config");
        std::fs::rename(git_dir.join("config"), &real_config).unwrap();
        std::os::unix::fs::symlink(&real_config, git_dir.join("config")).unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let _restore_ro = WritableOnDrop(ro_dir.clone());

        assert!(
            !repo.config_dir_writable_for(None),
            "symlink into read-only dir must report not writable"
        );
        assert!(
            !repo.config_dir_writable_for(Some(OsString::from(ro_dir.join("missing")))),
            "nonexistent GIT_CONFIG in read-only dir must report not writable"
        );
        assert!(
            repo.config_dir_writable_for(Some(OsString::from("relative-config"))),
            "relative GIT_CONFIG inside writable repo must report writable"
        );
    }

    /// Simultaneous config writers contending on `config.lock` (with Git's own
    /// lock timeout disabled) all succeed without premature failures.
    #[test]
    fn config_write_survives_concurrent_writers() {
        const WRITERS: usize = 4;
        let test = TestRepo::with_initial_commit();
        test.run_git(&["config", "core.configLockTimeout", "0"]);
        let root = test.root_path().to_path_buf();
        let barrier = std::sync::Barrier::new(WRITERS);

        // Return results rather than panicking between barriers so a failure on
        // one worker cannot strand the others on `barrier.wait()` until the
        // test harness times out.
        let results: Vec<_> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..WRITERS)
                .map(|id| {
                    let root = &root;
                    let barrier = &barrier;
                    s.spawn(move || {
                        let repo = Repository::at(root).unwrap();
                        let keep_key = format!("worktrunk.concurrent.keep{id}");
                        let drop_key = format!("worktrunk.concurrent.drop{id}");
                        barrier.wait();
                        let keep = repo.set_config(&keep_key, &format!("v{id}"));
                        barrier.wait();
                        let set_drop = repo.set_config(&drop_key, "tmp");
                        barrier.wait();
                        let unset_drop = repo.unset_config(&drop_key);
                        (keep, set_drop, unset_drop)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (keep, set_drop, unset_drop) in results {
            keep.unwrap();
            set_drop.unwrap();
            assert!(unset_drop.unwrap());
        }

        let fresh = Repository::at(&root).unwrap();
        for id in 0..WRITERS {
            assert_eq!(
                fresh
                    .config_value(&format!("worktrunk.concurrent.keep{id}"))
                    .unwrap()
                    .as_deref(),
                Some(format!("v{id}").as_str())
            );
            assert_eq!(
                fresh
                    .config_value(&format!("worktrunk.concurrent.drop{id}"))
                    .unwrap(),
                None
            );
        }
    }
}
