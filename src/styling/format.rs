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
    /// Leave every line whole: code a reader checks character for character,
    /// such as an approval preview or a config file.
    Keep,
    /// Truncate with an ellipsis, keeping columns aligned. Captured `wt list`
    /// tables take this: they illustrate output, and wrapping would shear
    /// their columns apart.
    Chop,
    /// Help examples. Code stays whole; a comment's text wraps onto lines
    /// that repeat its marker at its column, which still paste as comments;
    /// and lines that are text to read (command output, a plain block) wrap
    /// behind a dim `↪`. What is which comes from each segment's
    /// [`BreakPolicy`], set by the highlighter.
    Reflow,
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
        LineFit::Keep => lines,
        LineFit::Reflow => lines
            .into_iter()
            .flat_map(|line| reflow_line(line, width))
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

/// Fit one line of a help example; see [`LineFit::Reflow`]. A comment wraps
/// at its own column when that leaves a third of the width, else at the
/// line's indent. A line that fits comes back unchanged.
fn reflow_line(line: StyledLine, width: usize) -> Vec<StyledLine> {
    if advance(0, &line.plain_text()) <= width {
        return vec![line];
    }
    let dim = Style::new().dimmed();
    let wrapped = if line.segments.iter().all(|s| s.breaks == BreakPolicy::Text) {
        let mark = StyledString::styled("↪ ", dim);
        wrap_hanging(&line.segments, width, &StyledLine::new(), Some(mark))
    } else if let Some(at) = line
        .segments
        .iter()
        .position(|s| s.breaks == BreakPolicy::Comment)
    {
        let code = StyledLine {
            segments: line.segments[..at].to_vec(),
        };
        let comment = &line.segments[at..];
        // The marker is the comment's leading `#`s and the space after them.
        let text: String = comment.iter().map(|s| s.text.as_str()).collect();
        let hashes = text.len() - text.trim_start_matches('#').len();
        let marker_len = hashes + (text[hashes..].len() - text[hashes..].trim_start().len());
        let plain = code.plain_text();
        let column = advance(0, &plain);
        let mut rest = StyledLine::new();
        if width.saturating_sub(column) >= width.div_ceil(3) {
            rest.push_raw(" ".repeat(column));
        } else {
            rest.push_raw(&plain[..plain.len() - plain.trim_start().len()]);
        }
        rest.push(
            StyledString::new(&text[..marker_len], comment[0].style).breaking(BreakPolicy::Comment),
        );
        wrap_spans(comment, width, &code, &rest, LongWords::Keep)
    } else {
        return vec![line];
    };
    if wrapped.len() == 1 {
        return vec![line];
    }
    wrapped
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

    /// A comment after code wraps at its own column, tabs counted to their
    /// stops, each continuation repeating the marker; the code stays whole.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_reflow_wraps_a_comment_at_its_column() {
        let lines = fit_code_lines(
            highlight_bash("\tx=1 # one two three four five"),
            24,
            LineFit::Reflow,
        );
        let plain: Vec<String> = lines.iter().map(StyledLine::plain_text).collect();
        assert_eq!(
            plain,
            [
                "\tx=1 # one two",
                "            # three four",
                "            # five"
            ]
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
