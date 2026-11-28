//! Gutter formatting for quoted content
//!
//! Provides functions for formatting commands and configuration with visual gutters.

use anstyle::Style;

use super::highlighting::highlight_bash;
use super::line::{StyledLine, StyledString};
use super::terminal_width;
use super::wrap::{
    LongWords, chop_line, expand_tabs, leading_spaces, wrap_spans, wrap_styled_text,
};

/// How a code line wider than its space is fitted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LineFit {
    /// Wrap at spaces. Each continuation starts at the line's indent with a
    /// dim `↪`, so it can't be read as a line of its own: a comment's tail as
    /// a command, a value as a sibling key. Commands and examples take this.
    Wrap,
    /// Truncate with an ellipsis, keeping columns aligned. Captured `wt list`
    /// tables take this, since wrapping would shear their columns apart.
    Chop,
    /// Leave the line whole. Config files take this, so a reader's real file
    /// shows with its own line breaks.
    Keep,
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

/// Columns between tab stops in quoted code.
const TAB_WIDTH: usize = 4;

/// Formats text with a gutter (single-space with background color) on each line
///
/// This creates a subtle visual separator for quoted content like commands or configuration.
/// Text is automatically word-wrapped at terminal width to prevent overflow,
/// each continuation hanging at its line's indent.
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
    let gutter = super::GUTTER;
    let available_width = available_width(max_width);

    // Build lines without trailing newline - caller is responsible for element separation
    content
        .lines()
        .flat_map(|line| wrap_styled_text(line, available_width))
        .map(|line| format!("{gutter} {gutter:#} {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Fit code lines to `width` columns as `fit` says.
///
/// Tabs expand first, so an indent made of tabs hangs its continuations like
/// one made of spaces. The continuation indent is capped at half the width.
pub fn fit_code_lines(lines: Vec<StyledLine>, width: usize, fit: LineFit) -> Vec<StyledLine> {
    let dim = Style::new().dimmed();
    lines
        .into_iter()
        .map(|line| expand_tabs(line, TAB_WIDTH))
        .flat_map(|line| match fit {
            LineFit::Keep => vec![line],
            LineFit::Chop => vec![chop_line(line, width, StyledString::styled("…", dim))],
            LineFit::Wrap => {
                let mut rest = StyledLine::new();
                rest.push_raw(" ".repeat(leading_spaces(&line.segments).min(width / 2)));
                rest.push_styled("↪ ", dim);
                wrap_spans(
                    &line.segments,
                    width,
                    &StyledLine::new(),
                    &rest,
                    LongWords::Keep,
                )
            }
        })
        .collect()
}

/// Prefix each line with the house gutter: the colored bar and a space.
pub fn quote_in_gutter(lines: Vec<StyledLine>) -> Vec<StyledLine> {
    lines
        .into_iter()
        .map(|line| {
            let mut quoted = StyledLine::new();
            quoted.push_styled(" ", super::GUTTER);
            quoted.push_raw(" ");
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
    quote_in_gutter(fit_code_lines(lines, available_width(max_width), fit))
        .iter()
        .map(StyledLine::render)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The width left for content after the gutter; with no detectable terminal
/// width, everything fits.
fn available_width(max_width: Option<usize>) -> usize {
    max_width
        .or_else(terminal_width)
        .unwrap_or(usize::MAX)
        .saturating_sub(GUTTER_OVERHEAD)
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
    format_code_with_gutter(highlight_bash(content), None, LineFit::Wrap)
}

/// Like [`format_bash_with_gutter`], but truncates over-wide lines instead of
/// wrapping them. For pre-formatted tabular output where alignment matters more
/// than seeing every column (captured `wt list` tables in `--help`).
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
        [107m [0m word3 word4
        ");
    }

    /// A green style opened before an indent colors every wrapped piece.
    #[test]
    fn test_format_with_gutter_keeps_color_across_a_wrap() {
        let green = "\x1b[32m";
        let reset = "\x1b[0m";
        let line = format!("{green}    one two three four five six{reset}");
        assert_snapshot!(format_with_gutter(&line, Some(20)), @"
        [107m [0m [32m    one two three[0m
        [107m [0m     [32mfour five six[0m
        ");
    }

    /// A wrapped code line keeps its indent, and its continuation hangs there
    /// behind a dim mark; a tab indent counts like spaces.
    #[test]
    fn test_code_continuation_is_marked() {
        let dim = Style::new().dimmed();
        let line = |text: &str| {
            let mut line = StyledLine::new();
            line.push_styled(text, dim);
            line
        };
        let fitted = fit_code_lines(
            vec![
                line(
                    "summary = false    # Enable LLM branch summaries (requires [commit.generation])",
                ),
                line("\t\"head\": {\"sha\": \"05a4a45d\", \"subject\": \"Add login page\"}"),
            ],
            40,
            LineFit::Wrap,
        );
        assert_snapshot!(
            fitted.iter().map(StyledLine::plain_text).collect::<Vec<_>>().join("\n"),
            @r#"
        summary = false    # Enable LLM branch
        ↪ summaries (requires
        ↪ [commit.generation])
            "head": {"sha": "05a4a45d",
            ↪ "subject": "Add login page"}
        "#
        );
    }

    /// Bash syntax highlighting with gutter: single-line, multi-line, complex commands.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_format_bash_with_gutter() {
        assert_snapshot!(bash_at_width("echo hello", 80, LineFit::Wrap), @"[107m [0m [2m[34mecho[0m[2m hello[0m");
        assert_snapshot!(
            bash_at_width("echo line1\necho line2", 80, LineFit::Wrap),
            @"
        [107m [0m [2m[34mecho[0m[2m line1[0m
        [107m [0m [2m[34mecho[0m[2m line2[0m
        "
        );
        assert_snapshot!(
            bash_at_width("npm install && cargo build --release", 100, LineFit::Wrap),
            @"[107m [0m [2m[34mnpm[0m[2m install [0m[2m[36m&&[0m[2m [0m[2m[34mcargo[0m[2m build [0m[2m[36m--release[0m"
        );
    }

    /// `LineFit::Chop` truncates an over-wide line to a single gutter line ending in
    /// a dimmed ellipsis; `LineFit::Wrap` of the same content spills onto a marked
    /// continuation line instead. A line that fits is untouched — Chop and Wrap agree.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_format_bash_with_gutter_chop() {
        let wide = "echo one two three four five six seven eight";

        assert_snapshot!(
            bash_at_width(wide, 30, LineFit::Chop),
            @"[107m [0m [2m[34mecho[0m[2m one two three four fiv[0m[2m…[0m"
        );

        assert_snapshot!(
            bash_at_width(wide, 30, LineFit::Wrap),
            @"
        [107m [0m [2m[34mecho[0m[2m one two three four five[0m
        [107m [0m [2m↪ six seven eight[0m
        "
        );

        assert_eq!(
            bash_at_width("echo hi", 80, LineFit::Chop),
            bash_at_width("echo hi", 80, LineFit::Wrap),
        );
    }
}
