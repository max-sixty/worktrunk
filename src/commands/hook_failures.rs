//! Pending background hook failure notices.
//!
//! Background `post-*` hooks run detached through [`super::run_pipeline()`]. When
//! a step fails, the runner writes its diagnostic to `runner.log`, which
//! nothing reads back unless the user opens the logs by hand. This module
//! appends a structured record to `<wt-logs>/hook-failures.jsonl` on failure
//! and drains it before the next interactive `wt` command runs so failures
//! surface automatically.
//!
//! # Concurrency and isolation
//!
//! - **Append-only writes**: [`record_hook_failure`] opens
//!   `hook-failures.jsonl` via [`worktrunk::utils::open_log_file`] (`0o600` on
//!   Unix) and writes each JSON line with a single `write_all`, matching
//!   `commands.jsonl`.
//! - **Claim by rename**: the drain renames the file to a per-process name
//!   before reading it, so a record appended after the claim starts a fresh
//!   file for the next drain rather than being deleted unread, and concurrent
//!   drains never print the same batch twice.
//! - **Fast path**: when no failures are pending (`ENOENT`),
//!   [`surface_background_hook_failures`] returns after one failed rename.
//! - **Pre-dispatch drain**: surfacing runs before command dispatch, so
//!   warnings from an earlier run appear above the current command's output
//!   and never race hooks the current command spawns.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use ansi_str::AnsiStr as _;
use color_print::cformat;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use worktrunk::path::format_path_for_display;
use worktrunk::styling::{eprintln, hint_message, warning_message};

/// Top-level file in `wt_logs_dir()` holding unread background hook failures.
pub(crate) const HOOK_FAILURES_FILE: &str = "hook-failures.jsonl";

/// One recorded failure from a detached `wt hook run-pipeline` process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HookFailure {
    /// Hook label matching `HookSource::hook_label`
    /// (e.g. `"post-merge project:clippy"` or `"post-merge project hook"`).
    pub label: String,
    /// Plain single-line failure reason (e.g. `"exit code 1"`, `"killed by signal 9"`).
    pub detail: String,
    /// Path to the command's own log when the child ran, or `runner.log` when
    /// setup or spawning failed before execution.
    pub log_path: PathBuf,
}

/// Extract a clean, single-line summary from an anyhow error for display in a
/// hook-failure notice.
pub(crate) fn first_line_error_detail(error: &anyhow::Error) -> String {
    let formatted = format!("{error:#}");
    let stripped = formatted.ansi_strip();
    stripped
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("unknown error")
        .to_string()
}

/// Append one failure record to `<log_dir>/hook-failures.jsonl`.
///
/// Best-effort: I/O failures never interfere with hook execution or exit status.
pub(crate) fn record_hook_failure(log_dir: &Path, failure: &HookFailure) {
    let Ok(mut line) = serde_json::to_string(failure) else {
        return;
    };
    line.push('\n');

    let Ok(mut file) =
        worktrunk::utils::open_log_file(log_dir, Path::new(HOOK_FAILURES_FILE), true)
    else {
        return;
    };
    let _ = file.write_all(line.as_bytes());
}

/// Drain unread failures from `<log_dir>/hook-failures.jsonl` and print a
/// warning to stderr when any are present.
///
/// No-op inside background hooks (`in_background_hook`) and on warning-suppressed
/// surfaces (`warnings_suppressed`) so automated callers never swallow notices
/// meant for the user.
pub(crate) fn surface_background_hook_failures(log_dir: &Path) {
    if worktrunk::priority::in_background_hook() || worktrunk::config::warnings_suppressed() {
        return;
    }
    let failures = drain_hook_failures(log_dir);
    if let Some(rendered) = format_hook_failures(&failures) {
        eprintln!("{rendered}");
    }
}

/// Read and remove `<log_dir>/hook-failures.jsonl`, skipping any corrupt lines.
fn drain_hook_failures(log_dir: &Path) -> Vec<HookFailure> {
    let Some(claimed) = claim_hook_failures(log_dir) else {
        return Vec::new();
    };
    read_claimed_hook_failures(&claimed)
}

/// Move the pending file to a name only this process reads.
///
/// A record a background hook appends after the rename starts a fresh
/// `hook-failures.jsonl` for the next drain instead of being deleted unread,
/// and of two concurrent drains only one claims a given batch.
fn claim_hook_failures(log_dir: &Path) -> Option<PathBuf> {
    let claimed = log_dir.join(format!(
        "{HOOK_FAILURES_FILE}.draining-{}",
        std::process::id()
    ));
    fs::rename(log_dir.join(HOOK_FAILURES_FILE), &claimed).ok()?;
    Some(claimed)
}

fn read_claimed_hook_failures(claimed: &Path) -> Vec<HookFailure> {
    let content = fs::read_to_string(claimed).unwrap_or_default();
    let _ = fs::remove_file(claimed);

    content
        .lines()
        .filter_map(|line| serde_json::from_str::<HookFailure>(line).ok())
        .collect()
}

struct GroupedFailure {
    count: usize,
    detail: String,
    log_path: PathBuf,
}

fn format_hook_failures(failures: &[HookFailure]) -> Option<String> {
    if failures.is_empty() {
        return None;
    }

    let mut grouped: IndexMap<&str, GroupedFailure> = IndexMap::new();
    for failure in failures {
        grouped
            .entry(failure.label.as_str())
            .and_modify(|group| {
                group.count += 1;
                group.detail = failure.detail.clone();
                group.log_path = failure.log_path.clone();
            })
            .or_insert_with(|| GroupedFailure {
                count: 1,
                detail: failure.detail.clone(),
                log_path: failure.log_path.clone(),
            });
    }

    let blocks: Vec<String> = grouped
        .into_iter()
        .map(|(label, group)| {
            let display_path = format_path_for_display(&group.log_path);
            let (headline, log_label) = if group.count == 1 {
                (
                    cformat!("Background hook <bold>{label}</> failed ({})", group.detail),
                    "Log",
                )
            } else {
                (
                    cformat!(
                        "Background hook <bold>{label}</> failed {} times ({})",
                        group.count,
                        group.detail
                    ),
                    "Latest log",
                )
            };
            format!(
                "{}\n{}",
                warning_message(headline),
                hint_message(cformat!("{log_label} @ <underline>{display_path}</>"))
            )
        })
        .collect();

    Some(blocks.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use insta::assert_snapshot;

    fn sample_failure(label: &str, detail: &str, log_path: &str) -> HookFailure {
        HookFailure {
            label: label.to_string(),
            detail: detail.to_string(),
            log_path: PathBuf::from(log_path),
        }
    }

    #[test]
    fn drain_fast_paths_absent_and_empty() {
        let dir = worktrunk::testing::tempdir().unwrap();
        assert!(drain_hook_failures(dir.path()).is_empty());

        let path = dir.path().join(HOOK_FAILURES_FILE);
        fs::write(&path, "").unwrap();
        assert!(drain_hook_failures(dir.path()).is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn record_and_drain_roundtrip_and_skips_corrupt_lines() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let first = sample_failure(
            "post-merge project:clippy",
            "exit code 1",
            "/repo/.git/wt/logs/main/project/post-merge/clippy.log",
        );
        let second = sample_failure(
            "post-start user:dev",
            "exit code 2",
            "/repo/.git/wt/logs/main/user/post-start/dev.log",
        );

        record_hook_failure(dir.path(), &first);
        let path = dir.path().join(HOOK_FAILURES_FILE);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"not json\n\n")
            .unwrap();
        record_hook_failure(dir.path(), &second);

        assert_eq!(drain_hook_failures(dir.path()), vec![first, second]);
        assert!(!path.exists());

        // Unavailable log directory is ignored without panicking.
        let blocked = dir.path().join("not-a-directory");
        fs::write(&blocked, "keep").unwrap();
        record_hook_failure(&blocked, &sample_failure("a", "exit code 1", "/a.log"));
        assert_eq!(fs::read_to_string(&blocked).unwrap(), "keep");
    }

    #[test]
    fn record_written_during_drain_survives_for_the_next_drain() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let earlier = sample_failure("post-merge project:clippy", "exit code 1", "/a.log");
        let during = sample_failure("post-merge project:build", "exit code 101", "/b.log");

        record_hook_failure(dir.path(), &earlier);
        let claimed = claim_hook_failures(dir.path()).unwrap();
        // A background hook failing between the drain's claim and its read.
        record_hook_failure(dir.path(), &during);

        assert_eq!(read_claimed_hook_failures(&claimed), vec![earlier]);
        assert!(!claimed.exists());
        assert_eq!(drain_hook_failures(dir.path()), vec![during]);
        assert!(fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    #[test]
    fn format_single_repeated_and_multiple_failures() {
        assert!(format_hook_failures(&[]).is_none());

        let single = format_hook_failures(&[sample_failure(
            "post-merge project:clippy",
            "exit code 1",
            "/repo/.git/wt/logs/main/project/post-merge/clippy.log",
        )])
        .unwrap();
        assert_snapshot!(single.ansi_strip(), @"
        ▲ Background hook post-merge project:clippy failed (exit code 1)
        ↳ Log @ /repo/.git/wt/logs/main/project/post-merge/clippy.log
        ");

        let repeated = format_hook_failures(&[
            sample_failure(
                "post-merge project:clippy",
                "exit code 1",
                "/repo/.git/wt/logs/feat-a/project/post-merge/clippy.log",
            ),
            sample_failure(
                "post-merge project:clippy",
                "exit code 1",
                "/repo/.git/wt/logs/feat-b/project/post-merge/clippy.log",
            ),
        ])
        .unwrap();
        assert_snapshot!(repeated.ansi_strip(), @"
        ▲ Background hook post-merge project:clippy failed 2 times (exit code 1)
        ↳ Latest log @ /repo/.git/wt/logs/feat-b/project/post-merge/clippy.log
        ");

        let multiple = format_hook_failures(&[
            sample_failure(
                "post-merge project:clippy",
                "exit code 1",
                "/repo/.git/wt/logs/main/project/post-merge/clippy.log",
            ),
            sample_failure(
                "post-merge project:build",
                "exit code 101",
                "/repo/.git/wt/logs/feat-a/project/post-merge/build.log",
            ),
            sample_failure(
                "post-merge project:build",
                "exit code 101",
                "/repo/.git/wt/logs/feat-b/project/post-merge/build.log",
            ),
        ])
        .unwrap();
        assert_snapshot!(multiple.ansi_strip(), @"
        ▲ Background hook post-merge project:clippy failed (exit code 1)
        ↳ Log @ /repo/.git/wt/logs/main/project/post-merge/clippy.log
        ▲ Background hook post-merge project:build failed 2 times (exit code 101)
        ↳ Latest log @ /repo/.git/wt/logs/feat-b/project/post-merge/build.log
        ");
    }

    #[test]
    fn first_line_error_detail_strips_ansi_and_extra_lines() {
        let err = anyhow::anyhow!(cformat!("<red>first line</>\nsecond line"));
        assert_eq!(first_line_error_detail(&err), "first line");
    }
}
