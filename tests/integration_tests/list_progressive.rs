//! Tests for progressive rendering in `wt list`
//!
//! These tests capture multiple snapshots of the output as it renders,
//! verifying that the table structure appears first and data fills in progressively.
#![cfg(all(unix, feature = "shell-integration-tests"))]

use crate::common::progressive_output::{ProgressiveCaptureOptions, capture_progressive_output};
use crate::common::pty::{build_pty_command, exec_cmd_in_pty, exec_cmd_in_pty_prompted_with};
use crate::common::{TestRepo, repo, wt_bin};
use ansi_str::AnsiStr;
use rstest::rstest;

/// Run `wt list --progressive --branches` in a PTY of the given dimensions and
/// return its raw output stream after asserting exit code 0.
fn run_progressive_list_branches_in_pty(repo: &TestRepo, height: u16, width: u16) -> String {
    let pair = crate::common::open_pty_with_size(height, width);
    let cmd = build_pty_command(
        wt_bin().to_str().unwrap(),
        &["list", "--progressive", "--branches"],
        repo.root_path(),
        &repo.test_env_vars(),
        None,
    );
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let reader = pair.master.try_clone_reader().unwrap();
    let writer = pair.master.take_writer().unwrap();
    let (raw, exit_code) =
        crate::common::pty::read_pty_output(reader, writer, pair.master, &mut child);
    assert_eq!(exit_code, 0);
    raw
}

/// Loading footers distinguish inventory, visible rows, and task progress.
/// Capture the complete PTY stream so even a fast run exercises the counter,
/// including progress from off-screen rows.
#[test]
fn test_list_progressive_loading_footer() {
    let mut repo = TestRepo::standard_main_only();
    repo.add_worktree("feature-a");
    repo.add_worktree("feature-b");
    for branch in ["branch-a", "branch-b"] {
        repo.run_git(&["branch", branch]);
    }

    let progress_pattern =
        regex::Regex::new(r"○ (\d+)/(\d+) tasks complete — (\d+ worktrees[^\r\n]*)").unwrap();
    let mut previous_total = None;
    for (height, width, expected) in [
        (30, 150, "○ 3 worktrees, 2 branches — loading details…"),
        (
            7,
            150,
            "○ 3 worktrees, 2 branches — first 3 of 5 shown — loading details…",
        ),
        (
            7,
            60,
            "○ 3 worktrees, 2 branches — first 3 of 5 shown — loading de…",
        ),
    ] {
        let raw = run_progressive_list_branches_in_pty(&repo, height, width);
        let output = raw.ansi_strip();
        let loading_footers: Vec<_> = output
            .lines()
            .filter(|line| line.contains(" — loading "))
            .map(|line| &line[line.find('○').unwrap()..])
            .collect();
        assert!(
            !loading_footers.is_empty(),
            "initial footer missing: {output}"
        );
        for footer in loading_footers {
            assert_eq!(footer.trim_end(), expected);
        }
        let progress: Vec<_> = progress_pattern
            .captures_iter(&output)
            .map(|capture| {
                if width == 150 {
                    assert_eq!(
                        &capture[3],
                        expected
                            .strip_prefix("○ ")
                            .unwrap()
                            .strip_suffix(" — loading details…")
                            .unwrap()
                    );
                }
                (
                    capture[1].parse::<usize>().unwrap(),
                    capture[2].parse::<usize>().unwrap(),
                )
            })
            .collect();
        let total = progress.last().expect("task counter missing").1;
        assert!(total > 0);
        assert_eq!(progress.first(), Some(&(0, total)));
        assert_eq!(progress.last(), Some(&(total, total)));
        assert!(
            progress
                .iter()
                .all(|&(_, denominator)| denominator == total)
        );
        assert!(progress.windows(2).all(|pair| pair[0].0 <= pair[1].0));
        if let Some(previous_total) = previous_total {
            assert_eq!(
                total, previous_total,
                "clipping must not change task totals"
            );
        }
        previous_total = Some(total);
        assert!(
            output.contains("Showing 3 worktrees, 2 branches"),
            "final summary missing: {output}"
        );
    }
}

/// Keep one summary pending until the stall footer is visible, then let it
/// finish. Dropping the gate also releases the command if the test panics.
#[test]
fn test_list_progressive_stall_keeps_task_progress() {
    let mut repo = TestRepo::standard_main_only();
    repo.add_worktree("clean");
    std::fs::write(repo.root_path().join("file.txt"), "changed\n").unwrap();
    repo.write_test_config(
        r#"
[list]
columns = ["branch", "summary"]

[commit.generation]
command = 'cat >/dev/null; while [ -e "$WORKTRUNK_TEST_SUMMARY_GATE" ]; do sleep 0.05; done; echo Update content'
"#,
    );
    let mut gate = Some(tempfile::NamedTempFile::new_in(repo.home_path()).unwrap());
    let mut env = repo.test_env_vars();
    env.push((
        "WORKTRUNK_TEST_SUMMARY_GATE".to_owned(),
        gate.as_ref().unwrap().path().to_str().unwrap().to_owned(),
    ));
    let cmd = build_pty_command(
        wt_bin().to_str().unwrap(),
        &["list", "--progressive"],
        repo.root_path(),
        &env,
        None,
    );
    let stall_marker = "1/2 tasks complete — no recent progress;";
    let (raw, exit_code) = exec_cmd_in_pty_prompted_with(cmd, &[""], stall_marker, |_| {
        gate.take();
    });
    assert_eq!(exit_code, 0);
    let output = raw.ansi_strip();
    let stall = output
        .lines()
        .find(|line| line.contains(stall_marker))
        .unwrap();
    insta::assert_snapshot!(stall.trim(), @"○ 1/2 tasks complete — no recent progress; waiting on summary generation for main — 2 worktrees");
    assert!(output.contains("○ 2/2 tasks complete — 2 worktrees"));
    assert!(output.contains("Showing 2 worktrees"));
}

/// On an inactivity timeout, progressive `wt list` must finalize the table
/// *before* emitting the timeout warning so `finalize()` neither erases the
/// warning nor shifts cursor-up math (stranding skeleton rows in overflow mode).
#[test]
fn test_list_progressive_timeout_renders_after_table() {
    let mut repo = TestRepo::standard_main_only();
    for i in 1..=5 {
        repo.add_worktree(&format!("clean-{i}"));
    }
    std::fs::write(repo.root_path().join("file.txt"), "changed\n").unwrap();
    repo.write_test_config(
        r#"
[list]
columns = ["branch", "summary"]

[commit.generation]
command = 'cat >/dev/null; while [ -e "$WORKTRUNK_TEST_SUMMARY_GATE" ]; do sleep 0.05; done; echo Update content'
"#,
    );

    let gate = tempfile::NamedTempFile::new_in(repo.home_path()).unwrap();
    let mut env = repo.test_env_vars();
    env.push((
        "WORKTRUNK_TEST_SUMMARY_GATE".to_owned(),
        gate.path().to_str().unwrap().to_owned(),
    ));
    env.push((
        "WORKTRUNK_TEST_DRAIN_INACTIVITY_MS".to_owned(),
        "2000".to_owned(),
    ));

    // 6 rows in a 10-row terminal -> visible_rows = 4 < 6, exercising overflow
    // finalize (MoveUp + Clear(FromCursorDown)).
    let pair = crate::common::open_pty_with_size(10, 120);
    let cmd = build_pty_command(
        wt_bin().to_str().unwrap(),
        &["list", "--progressive"],
        repo.root_path(),
        &env,
        None,
    );
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().unwrap();
    let raw = crate::common::pty::read_pty_master_to_string(&mut reader);
    let exit_code = child.wait().unwrap().exit_code();
    drop(pair.master);
    // Release the blocked summary child so it exits immediately.
    drop(gate);
    assert_eq!(exit_code, 0);

    let mut parser = vt100::Parser::new(
        std::num::NonZeroU16::new(10).unwrap(),
        std::num::NonZeroU16::new(120).unwrap(),
        100,
    );
    parser.process(raw.as_bytes());
    insta::assert_snapshot!(parser.screen().contents(), @"
    + clean-2
    + clean-3
    + clean-4
    + clean-5

    ○ Showing 6 worktrees
    ▲ Listing worktrees timed out after 2s with no progress (5/6 tasks complete); incomplete tasks:
      main: summary generation
    ↳ To see which command stalled, re-run with -vv
    ");

    // Scroll back to the top and confirm the skeleton was completely erased
    // (header appears once, at row 0 of scrollback, with no stranded rows).
    parser.screen_mut().set_scrollback(100);
    let top = parser.screen().contents();
    assert_eq!(
        top.lines().filter(|l| l.contains("Branch")).count(),
        1,
        "header must appear once (no stranded skeleton rows):\n{top}"
    );
    assert!(
        top.lines().next().unwrap_or_default().contains("Branch"),
        "table header must start at row 0 of scrollback:\n{top}"
    );
}

/// Tests progressive rendering with multiple worktrees.
/// Verifies: headers appear immediately, dots decrease over time, all worktrees visible.
/// (Consolidates previous tests: rendering_basic, dots_decrease, many_worktrees)
#[rstest]
fn test_list_progressive_rendering(mut repo: TestRepo) {
    // Create many worktrees to ensure rendering takes time
    for i in 1..=10 {
        repo.add_worktree(&format!("branch-{:02}", i));
    }

    let output = capture_progressive_output(
        &repo,
        "list",
        &["--full", "--branches"],
        ProgressiveCaptureOptions::with_byte_interval(500),
    );

    // Basic assertions
    assert_eq!(output.exit_code, 0);
    assert!(
        output.stages.len() >= 3,
        "Should capture at least 3 stages with many worktrees, got {}",
        output.stages.len()
    );

    // Verify progressive filling: dots should decrease over time
    output.verify_progressive_filling().unwrap();

    // Verify table header appears in initial output
    let initial = output.initial().visible_text();
    assert!(
        initial.contains("Branch"),
        "Table header should appear immediately"
    );
    assert!(
        initial.contains("Status"),
        "Status column header should appear immediately"
    );

    // Verify final output has all worktrees
    let final_output = output.final_output();
    for i in 1..=10 {
        assert!(
            final_output.contains(&format!("branch-{:02}", i)),
            "Final output should contain branch-{:02}",
            i
        );
    }
}

/// Tests overflow mode: when worktrees exceed terminal height, the skeleton shows a subset,
/// then finalize erases and prints the complete table (scrolls naturally).
#[rstest]
fn test_list_progressive_overflow(mut repo: TestRepo) {
    // Create enough worktrees to overflow a 10-row terminal.
    // With height=10: visible_rows = 10 - 4 (header + spacer + footer + cursor)
    // = 6 (overflow omits prompt reserve). 10 worktrees + main = 11 rows.
    for i in 1..=10 {
        repo.add_worktree(&format!("overflow-{:02}", i));
    }

    let mut opts = ProgressiveCaptureOptions::with_byte_interval(500);
    opts.terminal_size = (10, 150); // Short terminal triggers overflow

    let output = capture_progressive_output(&repo, "list", &["--full", "--branches"], opts);

    assert_eq!(output.exit_code, 0);

    // The overflow finalize path erases the skeleton and prints the complete table,
    // which scrolls naturally. The vt100 parser (10 rows, no scrollback) only captures
    // the visible tail. Verify: the footer and later branches are visible, confirming
    // the overflow finalize path executed and printed the full table.
    let final_text = output.final_output();

    // Footer should be visible at the bottom
    assert!(
        final_text.contains("Showing"),
        "Footer should be visible after overflow finalize.\nFinal output:\n{final_text}"
    );

    // Later branches should be visible (earlier ones scrolled off the 10-row viewport)
    assert!(
        final_text.contains("overflow-10"),
        "Last branch should be visible.\nFinal output:\n{final_text}"
    );

    // No placeholder dots should remain — finalize printed real data
    assert!(
        !final_text.contains('·'),
        "No placeholder dots should remain after finalize.\nFinal output:\n{final_text}"
    );

    // Overflowing tables omit the prompt reserve: the cursor rests on the
    // bottom row of the 10-row terminal, with the footer directly above it.
    assert_eq!(
        output.final_cursor,
        (9, 0),
        "Cursor should rest on the bottom row of the 10-row terminal after \
         overflow finalize.\nFinal output:\n{final_text}"
    );
}

/// Fitting tables reserve up to two blank rows below the cursor from whatever
/// spare rows remain in the viewport, so a bottom-pinned table keeps its header
/// visible while absorbing a multi-line prompt at exit.
#[test]
fn test_list_progressive_prompt_reserve_at_bottom() {
    let repo = TestRepo::standard_main_only();
    for i in 1..=5 {
        repo.run_git(&["branch", &format!("branch-{i}")]);
    }
    // 6 rows total (main + 5 branches) need 10 rows without reserve
    // (header + 6 rows + spacer + footer + cursor).
    for (height, expected_reserve) in [(12u16, 2u16), (10, 0)] {
        let raw = run_progressive_list_branches_in_pty(&repo, height, 150);

        // Replay the PTY stream from the bottom row so the prompt reserve
        // actually scrolls the viewport and exercises the MoveUp boundary.
        let mut parser = vt100::Parser::new(
            std::num::NonZeroU16::new(height).unwrap(),
            std::num::NonZeroU16::new(150).unwrap(),
            0,
        );
        parser.process(&b"\r\n".repeat((height - 1) as usize));
        parser.process(raw.as_bytes());

        let screen = parser.screen();
        let contents = screen.contents();
        assert!(
            contents.contains("Branch"),
            "header scrolled off at height {height}:\n{contents}"
        );
        assert!(
            contents.contains("Showing 1 worktree, 5 branches"),
            "footer missing at height {height}:\n{contents}"
        );
        assert_eq!(
            screen.cursor_position(),
            (height - 1 - expected_reserve, 0),
            "expected {expected_reserve} reserved rows below cursor at height {height}:\n{contents}"
        );
    }
}

/// A wrapped final footer occupies several physical rows. The progressive
/// renderer must preserve every row instead of applying one width budget to
/// the whole string and replacing the continuation with an ellipsis.
#[rstest]
fn test_list_progressive_wraps_final_footer(mut repo: TestRepo) {
    for branch in ["feature-alpha", "feature-beta", "feature-gamma"] {
        repo.add_worktree(branch);
    }

    let mut opts = ProgressiveCaptureOptions::with_byte_interval(500);
    opts.terminal_size = (24, 40);

    let output = capture_progressive_output(&repo, "list", &[], opts);
    assert_eq!(output.exit_code, 0);

    let final_text = output.final_output();
    let footer = final_text
        .split_once("Showing")
        .map(|(_, footer)| footer)
        .expect("final output should contain the summary footer");
    assert!(footer.contains("hidden:"), "footer:\n{footer}");
    assert!(footer.contains("Path"), "footer:\n{footer}");
    assert!(
        !footer.lines().any(|line| line.trim() == "…"),
        "footer:\n{footer}"
    );

    // The footer redraw moves up exactly one row before clearing. An
    // off-by-one there would swallow the spacer and every assertion above
    // would still pass, since they only look below "Showing".
    let rows: Vec<_> = final_text.lines().collect();
    let footer_start = rows
        .iter()
        .position(|row| row.contains("Showing"))
        .expect("final output should contain the summary footer");
    assert!(
        rows[footer_start - 1].trim().is_empty(),
        "spacer row should survive the footer redraw.\nFinal output:\n{final_text}"
    );
}

/// Tests progressive rendering with no worktrees (fast path).
#[rstest]
fn test_list_progressive_fast_command(repo: TestRepo) {
    let output = capture_progressive_output(
        &repo,
        "list",
        &[],
        ProgressiveCaptureOptions::with_byte_interval(600),
    );

    assert_eq!(output.exit_code, 0);

    // Even fast commands should capture at least the final state
    assert!(
        !output.stages.is_empty(),
        "Should capture at least one snapshot"
    );

    assert!(
        output.final_output().contains("Branch"),
        "Should have table header"
    );

    // The prompt-reserve rows are emitted below the footer with the cursor
    // moved back over them: it rests directly under the last content row, so
    // a reserve/MoveUp mismatch would show up as a displaced cursor.
    let content_rows = output.final_output().trim_end().lines().count() as u16;
    assert_eq!(
        output.final_cursor,
        (content_rows, 0),
        "Cursor should rest directly under the footer.\nFinal output:\n{}",
        output.final_output()
    );
}

/// The progressive render applies the stream's resolved color choice to its
/// content: under `NO_COLOR` the raw PTY byte stream carries no SGR sequence
/// while the cursor-control CSI the in-place redraw is built on still flows —
/// distinguishing a stripped progressive render from a fall-through to the
/// buffered path, whose stream would carry no escapes at all. The forced run
/// proves the same command emits SGR when color is on, so the absence check
/// can't pass vacuously.
#[rstest]
fn test_list_progressive_honors_no_color(mut repo: TestRepo) {
    repo.add_worktree("feature-color");
    let sgr = regex::Regex::new(r"\x1b\[[0-9;]*m").unwrap();

    let capture = |no_color: bool| {
        let mut cmd = build_pty_command(
            wt_bin().to_str().unwrap(),
            &["list", "--full", "--branches"],
            repo.root_path(),
            &repo.test_env_vars(),
            None,
        );
        if no_color {
            // configure_pty_command sets the suite's CLICOLOR_FORCE=1, which
            // outranks NO_COLOR in anstream's resolution — remove it so the
            // choice resolves to Never.
            cmd.env_remove("CLICOLOR_FORCE");
            cmd.env("NO_COLOR", "1");
        }
        exec_cmd_in_pty(cmd, "")
    };

    let (plain, exit_code) = capture(true);
    assert_eq!(exit_code, 0);
    assert!(plain.contains("feature-color"), "output:\n{plain}");
    assert!(
        plain.contains("\x1b["),
        "cursor-control CSI should still flow under NO_COLOR:\n{plain:?}"
    );
    assert!(
        !sgr.is_match(&plain),
        "no SGR should reach the terminal under NO_COLOR:\n{plain:?}"
    );

    let (forced, exit_code) = capture(false);
    assert_eq!(exit_code, 0);
    assert!(
        sgr.is_match(&forced),
        "forced color should emit SGR:\n{forced:?}"
    );
}
