//! Gutter formatting for quoted content
//!
//! Provides functions for formatting commands and configuration with visual gutters.
//!
//! Code shows whole: every token as written, tabs and all, however wide,
//! since a reader copies it from help and shell-setup output and checks it in
//! an approval prompt. A terminal or pager that wraps a long line starts the
//! rest at column 0, outside the gutter bar, so it can't pass for a line of
//! code. Quoted text that isn't code (git output, file lists, error bodies)
//! wraps at spaces instead, each continuation behind a dim `↪` at the line's
//! indent, so a wrapped path in a file list doesn't read as a second file.

use anstyle::Style;

use super::highlighting::highlight_bash;
use super::line::{BreakPolicy, StyledLine, StyledString, truncate_visible};
use super::terminal_width;
use super::wrap::{LongWords, advance, wrap_hanging, wrap_spans, wrap_styled_line};

/// How a code line wider than its space is fitted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LineFit {
    /// Leave code whole, every line as written: a reader copies it or checks
    /// it character for character. A line that is text to read, such as
    /// command output or a block with no language (all its segments
    /// [`BreakPolicy::Text`]), wraps behind a dim `↪` at its indent. A
    /// comment after code wraps at its own column, each line starting `# `,
    /// when that column leaves a third of the width; a comment on a line of
    /// its own stays whole, since it may be a directive or a setting.
    Keep,
    /// Truncate with an ellipsis, keeping columns aligned. Captured `wt list`
    /// tables take this: they illustrate output, and wrapping would shear
    /// their columns apart.
    Chop,
}

/// Width overhead added by format_with_gutter()
///
/// The gutter formatting adds:
/// - 1 column: colored space (gutter)
/// - 1 column: regular space for padding
///
/// Total: 2 columns
///
/// This aligns with message symbols (1 char) + space (1 char) = 2 columns,
/// so gutter content starts at the same column as message text.
///
/// When passing widths to tools like git --stat-width, subtract this overhead
/// so the final output (content + gutter) fits within the terminal width.
pub const GUTTER_OVERHEAD: usize = 2;

/// Formats text with a gutter (single-space with background color) on each line
///
/// This creates a subtle visual separator for quoted content like git output or
/// error bodies. Text wraps at terminal width, each continuation behind a dim
/// `↪` at its line's indent. A tab counts to the next 8-column stop and stays
/// a tab.
///
/// # Arguments
/// * `content` - The text to format (preserves internal structure for multi-line)
/// * `max_width` - Optional maximum width (for testing). If None, auto-detects terminal width.
///
/// The gutter appears at column 0, followed by 1 space, then the content starts at column 2.
/// This aligns with message symbols (1 column) + space (1 column) = content at column 2.
///
/// # Example
/// ```
/// use worktrunk::styling::format_with_gutter;
///
/// print!("{}", format_with_gutter("hello world", Some(80)));
/// ```
pub fn format_with_gutter(content: &str, max_width: Option<usize>) -> String {
    let width = max_width.or_else(terminal_width).unwrap_or(usize::MAX);
    let mark = StyledString::styled("↪ ", Style::new().dimmed());

    // Build lines without trailing newline - caller is responsible for element separation
    content
        .lines()
        .flat_map(|line| wrap_styled_line(line, width, &gutter(), Some(mark.clone())))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Fit code lines to `width` columns as `fit` says.
pub fn fit_code_lines(lines: Vec<StyledLine>, width: usize, fit: LineFit) -> Vec<StyledLine> {
    match fit {
        LineFit::Keep => lines
            .into_iter()
            .flat_map(|line| {
                if advance(0, &line.plain_text()) <= width {
                    return vec![line];
                }
                if line.segments.iter().all(|s| s.breaks == BreakPolicy::Text) {
                    let mark = StyledString::styled("↪ ", Style::new().dimmed());
                    return wrap_hanging(&line.segments, width, &StyledLine::new(), Some(mark));
                }
                let at = line
                    .segments
                    .iter()
                    .position(|s| s.breaks == BreakPolicy::Comment);
                let Some(at) = at else { return vec![line] };
                let code = StyledLine {
                    segments: line.segments[..at].to_vec(),
                };
                let column = advance(0, &code.plain_text());
                if code.plain_text().trim().is_empty() || (width - column.min(width)) * 3 < width {
                    return vec![line];
                }
                let mut rest = StyledLine::new();
                rest.push_raw(" ".repeat(column));
                rest.push(StyledString::new("# ", line.segments[at].style));
                wrap_spans(&line.segments[at..], width, &code, &rest, LongWords::Keep)
            })
            .collect(),
        LineFit::Chop => {
            let dim = Style::new().dimmed();
            lines
                .into_iter()
                .map(|line| {
                    // truncate_visible ends a chopped line with `…` and a bare reset.
                    // Re-dim the ellipsis so it matches the dimmed block instead of
                    // rendering at full brightness.
                    let chopped = truncate_visible(&line.render(), width);
                    let chopped = match chopped.strip_suffix("…\u{1b}[0m") {
                        Some(head) => format!("{head}{dim}…{dim:#}"),
                        None => chopped,
                    };
                    let mut fitted = StyledLine::new();
                    fitted.push_raw(chopped);
                    fitted
                })
                .collect()
        }
    }
}

/// The house gutter: the colored bar and a space.
fn gutter() -> StyledLine {
    let mut gutter = StyledLine::new();
    gutter.push_styled(" ", super::GUTTER);
    gutter.push_raw(" ");
    gutter
}

/// Prefix each line with the house gutter.
pub fn quote_in_gutter(lines: Vec<StyledLine>) -> Vec<StyledLine> {
    lines
        .into_iter()
        .map(|line| {
            let mut quoted = gutter();
            quoted.extend(line);
            quoted
        })
        .collect()
}

/// Quote code lines in the house gutter, fitted to `max_width` (the terminal
/// width when `None`) as `fit` says. Returns no trailing newline.
pub fn format_code_with_gutter(
    lines: Vec<StyledLine>,
    max_width: Option<usize>,
    fit: LineFit,
) -> String {
    let width = max_width
        .or_else(terminal_width)
        .unwrap_or(usize::MAX)
        .saturating_sub(GUTTER_OVERHEAD);
    quote_in_gutter(fit_code_lines(lines, width, fit))
        .iter()
        .map(StyledLine::render)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Formats bash/shell commands with syntax highlighting and gutter
///
/// Uses unified highlighting (entire command at once) to preserve context across
/// line breaks. Multi-line strings are correctly highlighted.
///
/// Template syntax (`{{ }}`) is detected to avoid misinterpreting Jinja variables
/// as shell commands.
///
/// # Example
/// ```
/// use worktrunk::styling::format_bash_with_gutter;
///
/// print!("{}", format_bash_with_gutter("npm install --frozen-lockfile"));
/// ```
pub fn format_bash_with_gutter(content: &str) -> String {
    format_code_with_gutter(highlight_bash(content), None, LineFit::Keep)
}

/// Like [`format_bash_with_gutter`], but truncates over-wide lines. For
/// pre-formatted tabular output where alignment matters more than seeing
/// every column (captured `wt list` tables in `--help`).
pub fn format_bash_with_gutter_chopped(content: &str) -> String {
    format_code_with_gutter(highlight_bash(content), None, LineFit::Chop)
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;

    use super::*;

    fn bash_at_width(content: &str, width: usize, fit: LineFit) -> String {
        format_code_with_gutter(highlight_bash(content), Some(width), fit)
    }

    /// Gutter formatting: single, multiline, empty, and wrapping cases.
    #[test]
    fn test_format_with_gutter() {
        assert_snapshot!(format_with_gutter("hello", Some(80)), @"[107m [0m hello");
        assert_snapshot!(format_with_gutter("line1\nline2", Some(80)), @"
        [107m [0m line1
        [107m [0m line2
        ");
        assert_snapshot!(format_with_gutter("", Some(80)), @"");
        assert_snapshot!(format_with_gutter("word1 word2 word3 word4", Some(15)), @"
        [107m [0m word1 word2
        [107m [0m [2m↪ [0mword3 word4
        ");
    }

    /// A green style opened before an indent colors every wrapped piece, and
    /// each continuation is marked.
    #[test]
    fn test_format_with_gutter_keeps_color_across_a_wrap() {
        let green = Style::new().fg_color(Some(anstyle::AnsiColor::Green.into()));
        let line = format!("{green}    one two three four five six{green:#}");
        assert_snapshot!(format_with_gutter(&line, Some(22)), @"
        [107m [0m [32m    one two three[0m
        [107m [0m     [2m↪ [0m[32mfour five six[0m
        ");
    }

    /// A tab in quoted text counts to its stop and stays a tab.
    #[test]
    fn test_format_with_gutter_keeps_tabs() {
        let out = format_with_gutter("a\tb c d e f g h", Some(16));
        assert!(
            out.lines().next().is_some_and(|l| l.contains("a\tb")),
            "{out:?}"
        );
        assert_eq!(out.lines().count(), 2, "{out:?}");
    }

    /// Code shows whole, tabs and all, at any width.
    #[test]
    fn test_code_lines_stay_whole() {
        let command = "printf '%s' 'one\ttwo' && echo a long command line that runs past the width";
        let out = bash_at_width(command, 30, LineFit::Keep);
        assert_eq!(out.lines().count(), 1);
        assert!(
            ansi_str::AnsiStr::ansi_strip(&out).contains("'one\ttwo'"),
            "{out:?}"
        );
    }

    /// A comment on a line of its own stays whole, whatever it holds: a
    /// shebang's flags or a setting someone uncomments must survive a copy.
    /// A comment after code wraps at its own column, each line starting
    /// `# `, unless that column leaves under a third of the width.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_only_trailing_comments_wrap() {
        let fit = |script: &str, width: usize| -> Vec<String> {
            fit_code_lines(highlight_bash(script), width, LineFit::Keep)
                .iter()
                .map(StyledLine::plain_text)
                .collect()
        };
        assert_eq!(fit("#!/bin/bash -eu", 10), ["#!/bin/bash -eu"]);
        assert_eq!(
            fit("# command = \"claude -p --model=haiku\"", 20),
            ["# command = \"claude -p --model=haiku\""]
        );
        assert_eq!(
            fit("\tx=1 # one two three four five", 24),
            [
                "\tx=1 # one two",
                "            # three four",
                "            # five"
            ]
        );
        assert_eq!(
            fit("wt remove --force # delete it", 24),
            ["wt remove --force # delete it"]
        );
    }

    /// Bash syntax highlighting with gutter: single-line, multi-line, complex commands.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_format_bash_with_gutter() {
        assert_snapshot!(bash_at_width("echo hello", 80, LineFit::Keep), @"[107m [0m [2m[34mecho[0m[2m hello[0m");
        assert_snapshot!(
            bash_at_width("echo line1\necho line2", 80, LineFit::Keep),
            @"
        [107m [0m [2m[34mecho[0m[2m line1[0m
        [107m [0m [2m[34mecho[0m[2m line2[0m
        "
        );
        assert_snapshot!(
            bash_at_width("npm install && cargo build --release", 100, LineFit::Keep),
            @"[107m [0m [2m[34mnpm[0m[2m install [0m[2m[36m&&[0m[2m [0m[2m[34mcargo[0m[2m build [0m[2m[36m--release[0m"
        );
    }

    /// `LineFit::Chop` truncates an over-wide line to a single gutter line ending
    /// in a dimmed ellipsis. A line that fits is untouched.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_format_bash_with_gutter_chop() {
        let wide = "echo one two three four five six seven eight";
        assert_snapshot!(bash_at_width(wide, 30, LineFit::Chop), @"[107m [0m [2m[34mecho[0m[2m one two three four fiv[22m[2m…[0m");
        assert_eq!(
            bash_at_width("echo hi", 80, LineFit::Chop),
            bash_at_width("echo hi", 80, LineFit::Keep),
        );
        // A one-column budget leaves only the ellipsis.
        let one = fit_code_lines(highlight_bash("echo hi"), 1, LineFit::Chop);
        assert_eq!(ansi_str::AnsiStr::ansi_strip(&one[0].render()), "…");
    }
}
