//! Minimal markdown rendering for CLI help text.

use ansi_str::AnsiStr;
use anstyle::{AnsiColor, Color, Color as AnsiStyleColor, Style};
use crossterm::style::Attribute;
use termimad::{CompoundStyle, MadSkin, TableBorderChars};
use unicode_width::UnicodeWidthStr;

use worktrunk::styling::{
    DEFAULT_HELP_WIDTH, format_bash_with_gutter, format_bash_with_gutter_chopped, format_json,
    format_toml, format_with_gutter, wrap_styled_text, wrap_styled_text_hanging,
};

/// Table border style matching our help text format:
/// - Horizontal lines under headers with spaces between column segments
/// - No vertical borders
static HELP_TABLE_BORDERS: TableBorderChars = TableBorderChars {
    horizontal: '─',
    vertical: ' ',
    top_left_corner: ' ',
    top_right_corner: ' ',
    bottom_right_corner: ' ',
    bottom_left_corner: ' ',
    top_junction: ' ',
    right_junction: ' ',
    bottom_junction: ' ',
    left_junction: ' ',
    cross: ' ', // Space at intersections gives separate line segments
};

/// Create a termimad skin for help text tables
fn help_table_skin() -> MadSkin {
    let mut skin = MadSkin::no_style();
    skin.table_border_chars = &HELP_TABLE_BORDERS;
    // Render backtick-enclosed text as dimmed, matching render_inline_formatting().
    // This is needed for colorize_status_symbols() to find and recolor symbols
    // like `#` that appear in table cells.
    skin.inline_code = CompoundStyle::with_attr(Attribute::Dim);
    skin
}

/// Which markdown a body is, which sets how it renders.
///
/// `Help` is authored Markdown: help pages, and the summary tab's commit-style
/// summaries. A paragraph's source lines join and wrap as one (Markdown's soft
/// line breaks), wrapped lines hang under a list item's text or a clap entry's
/// description, and fenced code is quoted in the house gutter.
///
/// `Forge` is a PR or MR body or comment for the picker's `pr` and comments
/// panes. Each source line renders as its own line, as the forge shows a
/// comment, and fenced code renders flush and dim with no gutter, since the
/// panes are gutter-free.
#[derive(Clone, Copy, PartialEq)]
enum Dialect {
    Help,
    Forge,
}

/// Render markdown in help text to ANSI: green headers, inline formatting,
/// dimmed rules, colored status symbols, and fenced code quoted in the house
/// gutter.
///
/// If `width` is provided, prose and tables wrap to that width. Headers are
/// never wrapped.
pub(crate) fn render_markdown_in_help_with_width(help: &str, width: Option<usize>) -> String {
    render_markdown(help, width, Dialect::Help)
}

/// Like [`render_markdown_in_help_with_width`], but renders fenced code blocks
/// flush and dim rather than quoted in the house gutter — for the picker's `pr`
/// description pane, which renders the whole body gutter-free and flush-left.
pub(crate) fn render_markdown_flush(help: &str, width: Option<usize>) -> String {
    render_markdown(help, width, Dialect::Forge)
}

fn render_markdown(help: &str, width: Option<usize>, dialect: Dialect) -> String {
    let green = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Green)));

    let mut result = String::new();
    let mut in_code_block = false;
    let mut code_block_lang = String::new();
    let mut code_block_lines: Vec<&str> = Vec::new();
    let mut table_lines: Vec<&str> = Vec::new();
    // Set by a `<!-- wt list … -->` marker; consumed by the next code block.
    // Tags captured `wt list` output (pre-formatted tables) so it is chopped to
    // terminal width like real `wt list`, not word-wrapped (which shears columns).
    let mut chop_next_block = false;

    let lines: Vec<&str> = help.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();

        // HTML comments are expansion markers for web docs (see readme_sync.rs) and
        // don't render. A `<!-- wt list … -->` marker tags the captured `wt list`
        // output that immediately follows, so the next code block is chopped (below).
        // Only outside a fence: inside one the same text is content the block is
        // showing, and the picker's `pr`/comments panes render arbitrary forge
        // markdown, where a fenced HTML sample would otherwise lose the line.
        if !in_code_block && trimmed.starts_with("<!--") && trimmed.ends_with("-->") {
            let inner = trimmed
                .trim_start_matches("<!--")
                .trim_end_matches("-->")
                .trim();
            if inner.starts_with("wt list") {
                chop_next_block = true;
            }
            i += 1;
            continue;
        }

        // Handle code fences
        if let Some(after_fence) = trimmed.strip_prefix("```") {
            if !in_code_block {
                // Opening fence — extract language identifier
                code_block_lang = after_fence.trim().to_string();
                code_block_lines.clear();
                in_code_block = true;
            } else {
                // Closing fence — render the collected code block.
                result.push_str(&render_code_block(
                    &code_block_lines,
                    &code_block_lang,
                    chop_next_block,
                    width,
                    dialect,
                ));
                result.push('\n');
                in_code_block = false;
                // A marker applies only to the block right after it.
                chop_next_block = false;
            }
            i += 1;
            continue;
        }

        // Inside code blocks, collect lines for deferred rendering
        if in_code_block {
            code_block_lines.push(line);
            i += 1;
            continue;
        }

        // Detect markdown table rows
        if trimmed.starts_with('|') && trimmed.ends_with('|') {
            // Collect all consecutive table lines
            table_lines.clear();
            while i < lines.len() {
                let tl = lines[i].trim_start();
                if tl.starts_with('|') && tl.ends_with('|') {
                    table_lines.push(lines[i]);
                    i += 1;
                } else {
                    break;
                }
            }
            // Render the table, wrapping to fit terminal width if specified
            result.push_str(&render_table(&table_lines, width));
            continue;
        }

        // Horizontal rules (---, ***, ___) render as visible divider
        // No extra newlines - markdown source already has blank lines around ---
        //
        // TODO: We use `---` dividers instead of H1 headers because H1s break web docs
        // (pages already have a title from frontmatter). This decouples visual hierarchy
        // from heading semantics. Alternatives considered:
        // - Strip H1s during doc sync (demote to H2 for web)
        // - Treat `---` + H2 combo as "major section" (render H2 as UPPERCASE when preceded by ---)
        // - Use marker comments like `<!-- major -->` before H2
        // See git history for discussion.
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            let dimmed = Style::new().dimmed();
            let rule_width = width.unwrap_or(40);
            let rule: String = "─".repeat(rule_width);
            result.push_str(&format!("{dimmed}{rule}{dimmed:#}\n"));
            i += 1;
            continue;
        }

        // Outside code blocks, render markdown headers (never wrapped)
        // Visual hierarchy: H1 > H2 > H3 > H4
        // - H1: UPPERCASE green (most prominent, rarely used)
        // - H2: Bold green (major sections like "Examples", "Columns")
        // - H3: Normal green (subsections like "CI status", "commit object")
        // - H4: Bold (nested subsections like "Commit template")
        if let Some(header_text) = trimmed.strip_prefix("#### ") {
            let bold = Style::new().bold();
            let header_text = render_header_text(header_text);
            result.push_str(&format!("{bold}{header_text}{bold:#}\n"));
        } else if let Some(header_text) = trimmed.strip_prefix("### ") {
            let header_text = render_header_text(header_text);
            result.push_str(&format!("{green}{header_text}{green:#}\n"));
        } else if let Some(header_text) = trimmed.strip_prefix("## ") {
            let bold_green = Style::new()
                .bold()
                .fg_color(Some(Color::Ansi(AnsiColor::Green)));
            let header_text = render_header_text(header_text);
            result.push_str(&format!("{bold_green}{header_text}{bold_green:#}\n"));
        } else if let Some(header_text) = trimmed.strip_prefix("# ") {
            let header_text = render_header_text(header_text).to_uppercase();
            result.push_str(&format!("{green}{header_text}{green:#}\n"));
        } else {
            // Prose. In help, an unindented paragraph or list item takes in the
            // lines that continue it, so it wraps as one block at any width.
            let mut text = line.to_string();
            let plain = line.ansi_strip();
            if dialect == Dialect::Help && !plain.trim().is_empty() && !plain.starts_with(' ') {
                let content_column = list_marker_width(line);
                while let Some(next) = lines.get(i + 1)
                    && continues_paragraph(next, content_column)
                    && !text.ends_with("  ")
                {
                    text.push(' ');
                    text.push_str(next.trim_start());
                    i += 1;
                }
            }
            let formatted = render_inline_formatting(&text);
            if let Some(w) = width {
                let hang = hanging_column(&text, dialect);
                for wrapped_line in wrap_styled_text_hanging(&formatted, w, hang) {
                    result.push_str(&wrapped_line);
                    result.push('\n');
                }
            } else {
                result.push_str(&formatted);
                result.push('\n');
            }
        }
        i += 1;
    }

    // An opening fence with no closing one: render what it collected rather
    // than dropping it. Help pages are authored and balanced, but the picker's
    // `pr` and comments panes render arbitrary forge markdown, where an
    // unterminated fence would otherwise take the rest of the body with it.
    if in_code_block {
        result.push_str(&render_code_block(
            &code_block_lines,
            &code_block_lang,
            chop_next_block,
            width,
            dialect,
        ));
        result.push('\n');
    }

    // Color status symbols to match their descriptions
    colorize_status_symbols(&result)
}

/// Width of the list marker a line starts with (`- `, `* `, `+ `, `1. `), which
/// is where the item's text starts.
fn list_marker_width(line: &str) -> Option<usize> {
    if ["- ", "* ", "+ "]
        .iter()
        .any(|marker| line.starts_with(marker))
    {
        return Some(2);
    }
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    (digits > 0 && line[digits..].starts_with(". ")).then_some(digits + 2)
}

/// Whether `next` continues the paragraph or list item above it rather than
/// ending it or starting a block of its own. An unindented line continues
/// either (a lazy continuation); an indented one continues only a list item,
/// at the column of its text.
fn continues_paragraph(next: &str, content_column: Option<usize>) -> bool {
    // Clap's blank lines can hold a bare reset, so judge the visible text.
    let plain = next.ansi_strip();
    let trimmed = plain.trim_start();
    let indent = plain.len() - trimmed.len();
    if trimmed.is_empty() || (indent > 0 && Some(indent) != content_column) {
        return false;
    }
    let heading = trimmed.trim_start_matches('#');
    let starts_block = (heading.len() < trimmed.len() && heading.starts_with(' '))
        || (trimmed.starts_with('|') && trimmed.ends_with('|'))
        || trimmed.starts_with("```")
        || trimmed.starts_with("<!--")
        || trimmed.starts_with('>')
        || ["---", "***", "___"].contains(&trimmed)
        || list_marker_width(trimmed).is_some();
    !starts_block
}

/// The column a wrapped prose line's continuations start at. In help, they
/// hang under a list item's text, and under the description of a clap entry
/// (an indented `-h` option or subcommand, whose name and description clap
/// separates with two or more spaces and doesn't wrap). Otherwise they start
/// at the line's indent.
fn hanging_column(source: &str, dialect: Dialect) -> usize {
    let plain = source.ansi_strip();
    let rest = plain.trim_start_matches(' ');
    let indent = plain.len() - rest.len();
    if dialect == Dialect::Forge {
        return indent;
    }
    if let Some(marker) = list_marker_width(rest) {
        return indent + marker;
    }
    if indent >= 2
        && let Some(gap) = rest.find("  ")
    {
        let description = rest[gap..].trim_start_matches(' ');
        if !description.is_empty() {
            return plain[..plain.len() - description.len()].width();
        }
    }
    indent
}

/// Render one fenced code block's collected lines.
///
/// Flush mode dims each line with no gutter and no language-specific
/// highlighting, so the description pane stays gutter-free and flush-left; the
/// gutter mode quotes it in the house bar. Shared by the closing fence and by
/// the end-of-input flush, so an unterminated block renders exactly as the
/// same lines would with a closing fence.
fn render_code_block(
    code_block_lines: &[&str],
    code_block_lang: &str,
    chop_block: bool,
    width: Option<usize>,
    dialect: Dialect,
) -> String {
    let content = code_block_lines.join("\n");
    if dialect == Dialect::Forge {
        // Flush code feeds the gutter-free `pr`/comments panes. Wrap each
        // line to width (word-wrap, preserving indent) and dim every
        // resulting piece, so a long line doesn't overflow the pane — and,
        // when the comments pane re-quotes this in the house gutter, every
        // wrapped piece already fits, keeping the gutter's own wrap a no-op
        // and the dim consistent rather than landing only on the first line.
        let dim = Style::new().dimmed();
        return code_block_lines
            .iter()
            .flat_map(|l| width.map_or_else(|| vec![l.to_string()], |w| wrap_styled_text(l, w)))
            .map(|piece| format!("{dim}{piece}{dim:#}"))
            .collect::<Vec<_>>()
            .join("\n");
    }
    match code_block_lang {
        "toml" => format_toml(&content),
        "json" => format_json(&content),
        "console" => {
            // Strip `$ ` prompt from console blocks for copy-paste.
            // The prefix is preserved in source for web docs.
            let stripped = content
                .lines()
                .map(|l| l.strip_prefix("$ ").unwrap_or(l))
                .collect::<Vec<_>>()
                .join("\n");
            // Captured `wt list` tables (chop_block) are chopped to
            // width; hand-authored command sessions still word-wrap.
            if chop_block {
                format_bash_with_gutter_chopped(&stripped)
            } else {
                format_bash_with_gutter(&stripped)
            }
        }
        "bash" | "sh" => format_bash_with_gutter(&content),
        _ => {
            // Dim the content before adding gutter (format_with_gutter
            // doesn't style text; bash/toml formatters handle their own)
            let dim = Style::new().dimmed();
            let dimmed = code_block_lines
                .iter()
                .map(|l| format!("{dim}{l}{dim:#}"))
                .collect::<Vec<_>>()
                .join("\n");
            format_with_gutter(&dimmed, None)
        }
    }
}

/// Render a markdown table from help text using termimad
fn render_table(lines: &[&str], max_width: Option<usize>) -> String {
    render_table_with_termimad(lines, max_width)
}

/// Render a table from headers and rows using termimad.
///
/// Column widths are computed by termimad based on content. Cells are data —
/// var values, summary subjects, branch names — so each is escaped to print as
/// written, and the help-text preprocessing (link stripping, `\|` unescaping)
/// is skipped.
pub(crate) fn render_data_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let row_line = |cells: Vec<String>| format!("| {} |", cells.join(" | "));
    let mut lines = vec![
        row_line(headers.iter().map(|h| escape_table_cell(h)).collect()),
        format!("|{}|", vec!["---"; headers.len()].join("|")),
    ];
    lines.extend(
        rows.iter()
            .map(|row| row_line(row.iter().map(|cell| escape_table_cell(cell)).collect())),
    );

    help_table_skin()
        .text(&lines.join("\n"), Some(DEFAULT_HELP_WIDTH))
        .to_string()
}

/// Escape a data value for a termimad table cell: backslash-escape the
/// characters minimad gives meaning to (`|` splits cells; `*`, `~` and `` ` ``
/// style text), and flatten line breaks, which would end the row.
fn escape_table_cell(cell: &str) -> String {
    let mut escaped = String::with_capacity(cell.len());
    for c in cell.chars() {
        match c {
            '\\' | '|' | '*' | '~' | '`' => {
                escaped.push('\\');
                escaped.push(c);
            }
            '\n' | '\r' => escaped.push(' '),
            _ => escaped.push(c),
        }
    }
    escaped
}

/// Render a markdown table using termimad
///
/// Termimad handles column width calculation, cell wrapping, and alignment.
fn render_table_with_termimad(lines: &[&str], max_width: Option<usize>) -> String {
    if lines.is_empty() {
        return String::new();
    }

    // Preprocess lines to strip markdown links and unescape pipes
    // (termimad doesn't handle either)
    let width = max_width.unwrap_or(DEFAULT_HELP_WIDTH);
    let linkless: Vec<String> = lines
        .iter()
        .map(|line| strip_markdown_links(line))
        .collect();
    let markdown = wrap_table_cells(&linkless, width)
        .unwrap_or(linkless)
        .iter()
        .map(|line| unescape_table_pipes(line))
        .collect::<Vec<_>>()
        .join("\n");

    help_table_skin().text(&markdown, Some(width)).to_string()
}

/// Wrap a markdown table's cells at word boundaries into continuation rows, so
/// that it fits `width` without termimad narrowing a column below its longest
/// word, which termimad does by splitting the word ("collec" / "ted").
///
/// Columns narrow from the widest down, never below their longest word or
/// termimad's 3-column minimum. `None` when the table already fits, or when
/// its longest words can't fit side by side; termimad's own fitting stands
/// then.
fn wrap_table_cells(lines: &[String], width: usize) -> Option<Vec<String>> {
    // `None` for the delimiter row under the header
    let rows: Vec<Option<Vec<&str>>> = lines.iter().map(|line| table_cells(line)).collect();
    let columns = rows.iter().flatten().map(Vec::len).max()?;
    // termimad draws a border before each column and after the last
    let budget = width.checked_sub(columns + 1)?;
    let mut widths = vec![3; columns];
    let mut floors = vec![3; columns];
    for cells in rows.iter().flatten() {
        for (column, cell) in cells.iter().enumerate() {
            let words = cell_word_widths(cell);
            let cell_width = words.iter().sum::<usize>() + words.len() - 1;
            widths[column] = widths[column].max(cell_width);
            floors[column] = floors[column].max(words.into_iter().max().unwrap_or(0));
        }
    }
    if widths.iter().sum::<usize>() <= budget || floors.iter().sum::<usize>() > budget {
        return None;
    }
    while widths.iter().sum::<usize>() > budget {
        let widest = (0..columns)
            .filter(|&column| widths[column] > floors[column])
            .max_by_key(|&column| (widths[column], std::cmp::Reverse(column)))?;
        widths[widest] -= 1;
    }

    let mut wrapped = Vec::new();
    for (line, cells) in lines.iter().zip(&rows) {
        let Some(cells) = cells else {
            wrapped.push(line.clone());
            continue;
        };
        let cell_lines: Vec<Vec<String>> = cells
            .iter()
            .zip(&widths)
            .map(|(cell, &width)| wrap_table_cell(cell, width))
            .collect();
        let height = cell_lines.iter().map(Vec::len).max().unwrap_or(1);
        for row in 0..height {
            let row_cells: Vec<&str> = cell_lines
                .iter()
                .map(|lines| lines.get(row).map_or("", String::as_str))
                .collect();
            wrapped.push(format!("| {} |", row_cells.join(" | ")));
        }
    }
    Some(wrapped)
}

/// A markdown table row's cells, trimmed, split at pipes that aren't escaped
/// as `\|`. `None` for the delimiter row (`|---|:--:|`).
fn table_cells(line: &str) -> Option<Vec<&str>> {
    let inner = line.trim().strip_prefix('|')?;
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cells = Vec::new();
    let mut start = 0;
    let bytes = inner.as_bytes();
    for (i, &byte) in bytes.iter().enumerate() {
        if byte == b'|' && (i == 0 || bytes[i - 1] != b'\\') {
            cells.push(inner[start..i].trim());
            start = i + 1;
        }
    }
    cells.push(inner[start..].trim());
    let delimiter = cells
        .iter()
        .all(|cell| !cell.is_empty() && cell.chars().all(|c| c == '-' || c == ':'));
    (!delimiter).then_some(cells)
}

/// The inline spans open at some point in table-cell markdown: a code span
/// (`` ` ``), bold (`**`), italic (`*`) and strikethrough (`~~`), whose
/// markers termimad draws as styling rather than text.
#[derive(Clone, Copy, Default)]
struct CellSpans {
    code: bool,
    bold: bool,
    italic: bool,
    strike: bool,
}

impl CellSpans {
    /// Visible width of `word`, read from the spans open before it, leaving
    /// the spans open after it.
    fn advance(&mut self, word: &str) -> usize {
        let mut width = 0;
        let mut chars = word.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '`' => self.code = !self.code,
                '*' if !self.code && chars.peek() == Some(&'*') => {
                    chars.next();
                    self.bold = !self.bold;
                }
                '*' if !self.code => self.italic = !self.italic,
                '~' if !self.code && chars.peek() == Some(&'~') => {
                    chars.next();
                    self.strike = !self.strike;
                }
                _ => width += c.to_string().width(),
            }
        }
        width
    }

    /// Markers closing the open spans, innermost first.
    fn close(self) -> String {
        [
            (self.code, "`"),
            (self.italic, "*"),
            (self.bold, "**"),
            (self.strike, "~~"),
        ]
        .iter()
        .filter(|(open, _)| *open)
        .map(|(_, marker)| *marker)
        .collect()
    }

    /// Markers re-opening the open spans, outermost first.
    fn reopen(self) -> String {
        [
            (self.strike, "~~"),
            (self.bold, "**"),
            (self.italic, "*"),
            (self.code, "`"),
        ]
        .iter()
        .filter(|(open, _)| *open)
        .map(|(_, marker)| *marker)
        .collect()
    }
}

/// Visible widths of a table cell's space-separated words.
fn cell_word_widths(cell: &str) -> Vec<usize> {
    let mut spans = CellSpans::default();
    cell.split(' ').map(|word| spans.advance(word)).collect()
}

/// Wrap one table cell's markdown at spaces to `width`. A span that a break
/// falls inside is closed at the line's end and re-opened at the next line's
/// start, so each line is markdown of its own.
fn wrap_table_cell(cell: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut line_width = 0;
    let mut spans = CellSpans::default();
    for word in cell.split(' ') {
        let before = spans;
        let word_width = spans.advance(word);
        if line_width > 0 && line_width + 1 + word_width > width {
            line.push_str(&before.close());
            lines.push(std::mem::replace(&mut line, before.reopen()));
            line_width = 0;
        } else if line_width > 0 {
            line.push(' ');
            line_width += 1;
        }
        line.push_str(word);
        line_width += word_width;
    }
    lines.push(line);
    lines
}

/// Unescape pipe characters in markdown table cells: `\|` -> `|`
///
/// In markdown tables, `|` is the column delimiter. To include a literal pipe
/// character inside a cell, you escape it as `\|`. Termimad doesn't handle this
/// escape sequence, so we preprocess it.
fn unescape_table_pipes(line: &str) -> String {
    line.replace(r"\|", "|")
}

/// Strip markdown links, keeping only the link text: `[text](url)` -> `text`
///
/// Limitation: Links in clap help text may be broken across lines by clap's wrapping
/// before this function runs. The simple fix (setting `cmd.term_width(0)` to disable
/// clap's wrapping) doesn't work because clap provides proper indentation for option
/// description continuation lines — our `wrap_styled_text` would lose this alignment.
///
/// To support arbitrary markdown links in `--help`, we'd need to split help output at
/// `find_after_help_start()`, keep clap's wrapped Options section, get raw after_long_help
/// via `cmd.get_after_long_help()`, process it ourselves, then combine. This requires
/// restructuring since `cmd` is consumed by `try_get_matches_from_mut`.
///
/// Current workaround: Use plain URLs in src/cli/mod.rs (terminals auto-link `https://...`),
/// transform to markdown links for web docs in `post_process_for_html()`.
fn strip_markdown_links(line: &str) -> String {
    let mut result = String::new();
    let mut chars = line.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '[' {
            // Potential markdown link
            let mut link_text = String::new();
            let mut found_close = false;
            let mut bracket_depth = 0;

            for c in chars.by_ref() {
                if c == '[' {
                    bracket_depth += 1;
                    link_text.push(c);
                } else if c == ']' {
                    if bracket_depth == 0 {
                        found_close = true;
                        break;
                    }
                    bracket_depth -= 1;
                    link_text.push(c);
                } else {
                    link_text.push(c);
                }
            }

            if found_close && chars.peek() == Some(&'(') {
                chars.next(); // consume '('
                // Skip URL until closing ')'
                for c in chars.by_ref() {
                    if c == ')' {
                        break;
                    }
                }
                // Output just the link text
                result.push_str(&link_text);
            } else {
                // Not a valid link, output literally
                result.push('[');
                result.push_str(&link_text);
                if found_close {
                    result.push(']');
                }
            }
        } else {
            result.push(ch);
        }
    }

    result
}

/// Strip inline markdown markers from header text.
///
/// Headers render with a single uniform style (color and/or weight), so inline
/// `code` can't carry its own styling — the dim style's ANSI reset would
/// terminate the header's color partway through the line. We drop the backticks
/// and let the header style cover the whole heading; links are reduced to their
/// text, matching prose rendering.
fn render_header_text(text: &str) -> String {
    strip_markdown_links(text).replace('`', "")
}

/// Render inline markdown formatting (bold, inline code, links)
fn render_inline_formatting(line: &str) -> String {
    // First strip links, preserving link text (which may contain bold/code)
    let line = strip_markdown_links(line);

    let bold = Style::new().bold();
    let code = Style::new().dimmed();

    let mut result = String::new();
    let mut chars = line.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '`' {
            // Inline code
            let mut code_content = String::new();
            for c in chars.by_ref() {
                if c == '`' {
                    break;
                }
                code_content.push(c);
            }
            result.push_str(&format!("{code}{code_content}{code:#}"));
        } else if ch == '*' && chars.peek() == Some(&'*') {
            // Bold
            chars.next(); // consume second *
            let mut bold_content = String::new();
            while let Some(c) = chars.next() {
                if c == '*' && chars.peek() == Some(&'*') {
                    chars.next(); // consume closing **
                    break;
                }
                bold_content.push(c);
            }
            // Recursively process inline formatting within bold content
            let processed_content = render_inline_formatting(&bold_content);
            result.push_str(&format!("{bold}{processed_content}{bold:#}"));
        } else {
            result.push(ch);
        }
    }

    result
}

/// Add colors to status symbols in help text (matching wt list output colors)
fn colorize_status_symbols(text: &str) -> String {
    // Define semantic styles matching src/commands/list/model/status_symbols.rs StatusSymbols::symbols
    let error = Style::new().fg_color(Some(AnsiStyleColor::Ansi(AnsiColor::Red)));
    let warning = Style::new().fg_color(Some(AnsiStyleColor::Ansi(AnsiColor::Yellow)));
    let success = Style::new().fg_color(Some(AnsiStyleColor::Ansi(AnsiColor::Green)));
    let progress = Style::new().fg_color(Some(AnsiStyleColor::Ansi(AnsiColor::Blue)));
    let disabled = Style::new().fg_color(Some(AnsiStyleColor::Ansi(AnsiColor::BrightBlack)));
    let working_tree = Style::new().fg_color(Some(AnsiStyleColor::Ansi(AnsiColor::Cyan)));
    let changes_requested = Style::new().fg_color(Some(AnsiStyleColor::Ansi(AnsiColor::Magenta)));
    let pending_review = Style::new().fg_color(Some(AnsiStyleColor::Ansi(AnsiColor::Cyan)));

    // Pattern for dimmed text (from inline `code` rendering)
    // render_inline_formatting wraps backticked text in dimmed style
    let dim = Style::new().dimmed();

    // Helper to create dimmed symbol pattern and its colored replacement
    let replace_dim = |text: String, sym: &str, style: Style| -> String {
        let dimmed = format!("{dim}{sym}{dim:#}");
        let colored = format!("{style}{sym}{style:#}");
        text.replace(&dimmed, &colored)
    };

    let mut result = text.to_string();

    // Working tree symbols: CYAN
    result = replace_dim(result, "+", working_tree);
    result = replace_dim(result, "!", working_tree);
    result = replace_dim(result, "?", working_tree);

    // Conflicts: ERROR (red)
    result = replace_dim(result, "✘", error);

    // Git operations, MergeTreeConflicts: WARNING (yellow)
    result = replace_dim(result, "↻", warning);
    result = replace_dim(result, "✗", warning);

    // Worktree state: Prunable/Locked (yellow)
    result = replace_dim(result, "⊟", warning);
    result = replace_dim(result, "⊞", warning);

    // CI legend samples: replace dimmed `#` followed by a color name
    let dimmed_hash = format!("{dim}#{dim:#}");
    result = result
        .replace(
            &format!("{dimmed_hash} green"),
            &format!("{success}#{success:#} green"),
        )
        .replace(
            &format!("{dimmed_hash} blue"),
            &format!("{progress}#{progress:#} blue"),
        )
        .replace(
            &format!("{dimmed_hash} red"),
            &format!("{error}#{error:#} red"),
        )
        .replace(
            &format!("{dimmed_hash} magenta"),
            &format!("{changes_requested}#{changes_requested:#} magenta"),
        )
        .replace(
            &format!("{dimmed_hash} cyan"),
            &format!("{pending_review}#{pending_review:#} cyan"),
        )
        .replace(
            &format!("{dimmed_hash} yellow"),
            &format!("{warning}#{warning:#} yellow"),
        )
        .replace(
            &format!("{dimmed_hash} gray"),
            &format!("{disabled}#{disabled:#} gray"),
        )
        // CI error indicator: ⚠ symbol (also rendered dimmed initially)
        .replace(
            &format!("{dim}⚠{dim:#} yellow"),
            &format!("{warning}⚠{warning:#} yellow"),
        );

    // Symbols that should remain dimmed are already dimmed from backtick rendering:
    // - Main state: _ (same commit), ⊂ (content integrated), ^, ↑, ↓, ↕
    // - Upstream divergence: |, ⇡, ⇣, ⇅
    // - Worktree state: / (branch without worktree)

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use insta::assert_snapshot;

    /// Test helper: render markdown without prose wrapping
    fn render_markdown_in_help(help: &str) -> String {
        render_markdown_in_help_with_width(help, None)
    }

    // ============================================================================
    // strip_markdown_links / unescape_table_pipes (exact transformations)
    // ============================================================================

    #[test]
    fn test_render_inline_formatting_strips_links() {
        assert_eq!(render_inline_formatting("[text](url)"), "text");
        assert_eq!(
            render_inline_formatting("See [wt hook](/hook/) for details"),
            "See wt hook for details"
        );
    }

    #[test]
    fn test_render_inline_formatting_nested_brackets() {
        assert_eq!(
            render_inline_formatting("[text [with brackets]](url)"),
            "text [with brackets]"
        );
    }

    #[test]
    fn test_render_inline_formatting_multiple_links() {
        assert_eq!(render_inline_formatting("[a](b) and [c](d)"), "a and c");
    }

    #[test]
    fn test_render_inline_formatting_malformed_links() {
        // Missing URL - preserved literally
        assert_eq!(render_inline_formatting("[text]"), "[text]");
        // Unclosed bracket - preserved literally
        assert_eq!(render_inline_formatting("[text"), "[text");
        // Not followed by ( - preserved literally
        assert_eq!(render_inline_formatting("[text] more"), "[text] more");
    }

    #[test]
    fn test_render_inline_formatting_preserves_bold_and_code() {
        assert_eq!(
            render_inline_formatting("**bold** and `code`"),
            "\u{1b}[1mbold\u{1b}[0m and \u{1b}[2mcode\u{1b}[0m"
        );
    }

    #[test]
    fn test_unescape_table_pipes() {
        assert_eq!(unescape_table_pipes(r"a \| b"), "a | b");
        assert_eq!(
            unescape_table_pipes(r"\| start \| end \|"),
            "| start | end |"
        );
        assert_eq!(unescape_table_pipes("no pipes here"), "no pipes here");
        assert_eq!(unescape_table_pipes("a | b"), "a | b");
    }

    // ============================================================================
    // render_inline_formatting (ANSI styling)
    // ============================================================================

    #[test]
    fn test_render_inline_formatting_styles() {
        // Inline code
        let code = render_inline_formatting("`code`");
        assert_snapshot!(code, @"[2mcode[0m");

        // Bold
        let bold = render_inline_formatting("**bold**");
        assert_snapshot!(bold, @"[1mbold[0m");

        // Nested: code inside bold
        let bold_code = render_inline_formatting("**`wt list`:**");
        assert_snapshot!(bold_code, @"[1m[2mwt list[0m:[0m");

        // Mixed formatting
        let mixed = render_inline_formatting("text `code` more **bold** end");
        assert_snapshot!(mixed, @"text [2mcode[0m more [1mbold[0m end");

        // Backticks inside link text
        let link_code = render_inline_formatting("See [`wt hook`](/hook/) for details");
        assert_snapshot!(link_code, @"See [2mwt hook[0m for details");

        // Unclosed backtick
        let unclosed_code = render_inline_formatting("`unclosed");
        assert_snapshot!(unclosed_code, @"[2munclosed[0m");

        // Unclosed bold
        let unclosed_bold = render_inline_formatting("**unclosed");
        assert_snapshot!(unclosed_bold, @"[1munclosed[0m");
    }

    // ============================================================================
    // render_markdown_in_help
    // ============================================================================

    #[test]
    fn test_render_markdown_in_help_headers() {
        // All header levels in one snapshot to show the visual hierarchy:
        // H1: UPPERCASE green, H2: bold green, H3: green, H4: bold
        let md = "# Title\n## Section\n### Subsection\n#### Nested";
        let result = render_markdown_in_help(md);
        assert_snapshot!(result, @"
        [32mTITLE[0m
        [1m[32mSection[0m
        [32mSubsection[0m
        [1mNested[0m
        ");
    }

    #[test]
    fn test_render_markdown_in_help_header_inline_code() {
        // Inline `code` and links in headers are reduced to plain text so the
        // header's own style covers the whole line (no literal backticks, no
        // mid-line ANSI reset). Real case: `### Command log (`commands.jsonl`)`
        // on the `wt config state logs` page.
        let md = "### `--stage`\n#### Run `wt merge`\n## See [the docs](/x/)";
        let result = render_markdown_in_help(md);
        assert_snapshot!(result, @"
        [32m--stage[0m
        [1mRun wt merge[0m
        [1m[32mSee the docs[0m
        ");
    }

    #[test]
    fn test_render_markdown_in_help_horizontal_rule() {
        let result = render_markdown_in_help("before\n\n---\n\n## Section");
        assert_snapshot!(result, @"
        before

        [2m────────────────────────────────────────[0m

        [1m[32mSection[0m
        ");
    }

    #[test]
    fn test_render_markdown_in_help_console_strips_dollar() {
        // Console blocks strip `$ ` for copy-paste; web docs keep it
        let result = render_markdown_in_help("```console\n$ wt step deploy\n$ wt list\n```");
        let stripped = ansi_str::AnsiStr::ansi_strip(&result);
        assert!(
            !stripped.contains("$ "),
            "terminal output should not contain '$ ' prompt: {stripped}"
        );
        assert!(stripped.contains("wt step deploy"));
        assert!(stripped.contains("wt list"));
    }

    #[test]
    fn test_render_markdown_in_help_code_block() {
        let result = render_markdown_in_help("```\ncode here\n```\nafter");
        assert_snapshot!(result, @"
        [107m [0m [2mcode here[0m
        after
        ");
    }

    #[test]
    fn test_render_markdown_in_help_toml_code_block() {
        let result = render_markdown_in_help("```toml\n[section]\nkey = \"value\"\n```\nafter");
        assert_snapshot!(result, @r#"
        [107m [0m [2m[36m[section][0m
        [107m [0m [2mkey = [0m[2m[32m"value"[0m
        after
        "#);
    }

    #[test]
    fn test_render_markdown_in_help_html_comment() {
        let result = render_markdown_in_help("<!-- comment -->\nvisible");
        assert_snapshot!(result, @"visible");
    }

    #[test]
    fn test_html_comment_inside_a_code_block_is_content() {
        // Forge markdown can contain fenced HTML samples. A comment inside the
        // fence is content even when it matches a docs expansion marker.
        let result = render_markdown_flush("```html\n<!-- wt list -->\n<p>body</p>\n```", None);
        assert_snapshot!(result, @"
        [2m<!-- wt list -->[0m
        [2m<p>body</p>[0m
        ");
    }

    #[test]
    fn test_unterminated_fence_still_renders_its_content() {
        // A PR description or comment can open a fence and never close it. The
        // panes render that markdown verbatim from the forge, so the block is
        // flushed at end of input rather than swallowing the rest of the body.
        let result = render_markdown_flush("before\n```sh\nwt list\nwt merge", None);
        assert_snapshot!(result, @"
        before
        [2mwt list[0m
        [2mwt merge[0m
        ");
    }

    #[test]
    fn test_unterminated_fence_keeps_the_gutter_form_too() {
        // The same flush in gutter mode, so both render contexts are pinned:
        // the block keeps its language handling rather than being dropped.
        let result = render_markdown_in_help("before\n```\ncode here");
        assert_snapshot!(result, @"
        before
        [107m [0m [2mcode here[0m
        ");
    }

    #[test]
    fn test_render_markdown_in_help_plain_text() {
        let result = render_markdown_in_help("Just plain text");
        assert_snapshot!(result, @"Just plain text");
    }

    #[test]
    fn test_render_markdown_in_help_table() {
        let result = render_markdown_in_help("| A | B |\n| --- | --- |\n| 1 | 2 |");
        assert_snapshot!(result, @"
         A   B  
        ─── ─── 
        1   2
        ");
    }

    // ============================================================================
    // render_data_table
    // ============================================================================

    #[test]
    fn test_render_data_table_basic() {
        let rows = vec![
            vec!["Alice".into(), "42".into()],
            vec!["Bob".into(), "7".into()],
        ];
        let result = render_data_table(&["Name", "Score"], &rows);
        assert_snapshot!(result, @"
        Name  Score 
        ───── ───── 
        Alice 42    
        Bob   7
        ");
    }

    /// Cells hold data (var values, summary subjects, branch names), not
    /// markdown: a `|` stays in its cell, and `*`, `` ` ``, `\`, `[x](y)` and a
    /// line break print as written rather than restyling or splitting the row.
    #[test]
    fn test_render_data_table_cells_are_literal() {
        let rows = vec![
            vec!["a|b".into(), "x *y* `z` \\ [l](u)".into()],
            vec!["two\nlines".into(), "ok".into()],
        ];
        let result = render_data_table(&["K", "V"], &rows);
        assert_snapshot!(result, @r"
            K             V          
        ───────── ────────────────── 
        a|b       x *y* `z` \ [l](u) 
        two lines ok
        ");
    }

    #[test]
    fn test_render_data_table_empty_rows() {
        let result = render_data_table(&["A", "B"], &[]);
        assert_snapshot!(result, @"
         A   B  
        ─── ───
        ");
    }

    // ============================================================================
    // colorize_status_symbols
    // ============================================================================

    #[test]
    fn test_colorize_status_symbols() {
        let dim = Style::new().dimmed();

        // Working tree symbols → cyan
        let working_tree = colorize_status_symbols(&format!("{dim}+{dim:#} staged"));
        assert_snapshot!(working_tree, @"[36m+[0m staged");

        // Conflicts → red
        let conflicts = colorize_status_symbols(&format!("{dim}✘{dim:#} conflicts"));
        assert_snapshot!(conflicts, @"[31m✘[0m conflicts");

        // Git operations → yellow
        let git_ops = colorize_status_symbols(&format!("{dim}↻{dim:#} rebase"));
        assert_snapshot!(git_ops, @"[33m↻[0m rebase");

        // CI legend samples: dimmed `#` + color name recolors the sample
        let ci_passed = colorize_status_symbols(&format!("{dim}#{dim:#} green"));
        assert_snapshot!(ci_passed, @"[32m#[0m green");

        let ci_failed = colorize_status_symbols(&format!("{dim}#{dim:#} red"));
        assert_snapshot!(ci_failed, @"[31m#[0m red");

        let ci_review = colorize_status_symbols(&format!("{dim}#{dim:#} magenta"));
        assert_snapshot!(ci_review, @"[35m#[0m magenta");
    }

    #[test]
    fn test_colorize_status_symbols_no_change() {
        let input = "plain text here";
        let result = colorize_status_symbols(input);
        assert_eq!(result, input);
    }

    // ============================================================================
    // render_table
    // ============================================================================

    #[test]
    fn test_render_table_escaped_pipe() {
        let lines = vec![
            "| Category | Symbol | Meaning |",
            "| --- | --- | --- |",
            r"| Remote | `\|` | In sync |",
        ];
        let result = render_table(&lines, None);
        assert_snapshot!(result, @"
        Category Symbol Meaning 
        ──────── ────── ─────── 
        Remote   [2m|[0m      In sync
        ");
    }

    #[test]
    fn test_render_table_column_alignment() {
        let lines = vec![
            "| Short | LongerHeader |",
            "| ----- | ------------ |",
            "| A | B |",
        ];
        let result = render_table(&lines, None);
        assert_snapshot!(result, @"
        Short LongerHeader 
        ───── ──────────── 
        A     B
        ");
    }

    #[test]
    fn test_render_table_uneven_columns() {
        let lines = vec!["| A | B | C |", "| --- | --- | --- |", "| 1 | 2 |"];
        let result = render_table(&lines, None);
        assert_snapshot!(result, @"
         A   B   C  
        ─── ─── ─── 
        1   2
        ");
    }

    #[test]
    fn test_render_table_no_separator() {
        let lines = vec!["| A | B |", "| 1 | 2 |"];
        let result = render_table(&lines, None);
        assert_snapshot!(result, @"
        A   B  
        1   2
        ");
    }

    #[test]
    fn test_render_table_ragged_narrow_does_not_panic() {
        // Regression for #3407. termimad <= 0.34.1 panicked with an out-of-bounds
        // index when a *ragged* table — a row with more cells than the header —
        // was rendered at a narrow width: its column fitter (`Table::fix_columns`
        // in termimad's src/tbl.rs) took an error path that skipped cell padding,
        // then indexed past the shorter row. PR-comment markdown is untrusted and
        // can contain such a table, and the picker renders comment bodies through
        // here, so this used to abort `wt switch`. Fixed upstream in termimad
        // 0.35.1 (Canop/termimad#77); this guards against a regression or an
        // accidental downgrade — the render must complete rather than panicking.
        let lines = vec![
            "| Key | Value |",
            "| --- | --- |",
            "| alpha | beta | gamma | delta | epsilon | zeta |",
        ];
        // The bug manifested as an out-of-bounds panic *during* rendering in the
        // narrow-width band (16/20/24). termimad wraps cells hard and drops
        // columns to fit width 20, so we don't assert on specific cell text —
        // reaching this line at all is the proof the panic is gone.
        let result = render_table(&lines, Some(20));
        assert!(
            !result.is_empty(),
            "render should complete and produce output"
        );
    }

    #[test]
    fn test_render_markdown_in_help_table_wrapping() {
        let help = r#"### Other environment variables

| Variable | Purpose |
|----------|---------|
| `WORKTRUNK_BIN` | Override binary path for shell wrappers (useful for testing dev builds) |
| WORKTRUNK_CONFIG_PATH | Override user config file location |
| `WORKTRUNK_MAX_CONCURRENT_COMMANDS` | Max parallel git commands (default: 32). Lower if hitting resource limits. |
| NO_COLOR | Disable colored output (standard) |
"#;
        let result = render_markdown_in_help_with_width(help, Some(80));
        assert_snapshot!(result, @"
        [32mOther environment variables[0m

                     Variable                              Purpose                  
         ───────────────────────────────── ──────────────────────────────────────── 
         [2mWORKTRUNK_BIN[0m                     Override binary path for shell wrappers  
                                           (useful for testing dev builds)          
         WORKTRUNK_CONFIG_PATH             Override user config file location       
         [2mWORKTRUNK_MAX_CONCURRENT_COMMANDS[0m Max parallel git commands (default: 32). 
                                           Lower if hitting resource limits.        
         NO_COLOR                          Disable colored output (standard)
        ");
    }

    fn plain(rendered: &str) -> String {
        rendered.ansi_strip().into_owned()
    }

    /// A paragraph hard-wrapped in the source reflows as one block, as
    /// Markdown joins soft line breaks, instead of keeping the source's
    /// short lines.
    #[test]
    fn test_hard_wrapped_paragraph_reflows() {
        let help = "The last subcolumn shows the branch's marker, set with\n\
                    `wt config state marker set` — usually an\n\
                    emoji saying what the branch is for.\n\
                    \n\
                    Next paragraph.";
        assert_snapshot!(plain(&render_markdown_in_help_with_width(help, Some(60))), @"
        The last subcolumn shows the branch's marker, set with wt
        config state marker set — usually an emoji saying what the
        branch is for.

        Next paragraph.
        ");
    }

    /// A list item takes in its continuation lines and hangs its wrapped lines
    /// under its text; the next item, a heading and a table each end the block.
    #[test]
    fn test_list_item_reflows_and_hangs() {
        let help = "- `{{ owner }}` — primary remote owner path (may include\n  \
                    subgroups like `group/subgroup`)\n\
                    - `{{ repo }}` — directory name\n\
                    ## Heading\n\
                    text\n\
                    | A | B |\n\
                    | --- | --- |";
        assert_snapshot!(plain(&render_markdown_in_help_with_width(help, Some(50))), @"
        - {{ owner }} — primary remote owner path (may
          include subgroups like group/subgroup)
        - {{ repo }} — directory name
        Heading
        text
          A   B  
         ─── ───
        ");
    }

    /// Clap's blank line between a command's title and its description holds a
    /// bare reset; it still separates them.
    #[test]
    fn test_blank_line_holding_a_reset_ends_the_paragraph() {
        let reset = anstyle::Reset;
        let help =
            format!("wt config - Manage configs{reset}\n{reset}\nIncludes shell integration.");
        assert_snapshot!(plain(&render_markdown_in_help_with_width(&help, Some(80))), @"
        wt config - Manage configs

        Includes shell integration.
        ");
    }

    /// Forge markdown keeps each source line, as the forge shows a comment.
    #[test]
    fn test_forge_markdown_keeps_source_lines() {
        let body = "first line\nsecond line";
        assert_snapshot!(plain(&render_markdown_flush(body, Some(80))), @"
        first line
        second line
        ");
    }

    /// A `-h` option's description wraps under its own column, the way clap
    /// would lay it out, rather than under the option's indent.
    #[test]
    fn test_short_help_option_hangs_at_description_column() {
        let help = "Options:\n      --format <FORMAT>  Output format [default: table] [possible values: table, json]\n  -h, --help             Print help";
        assert_snapshot!(plain(&render_markdown_in_help_with_width(help, Some(60))), @"
        Options:
              --format <FORMAT>  Output format [default: table]
                                 [possible values: table, json]
          -h, --help             Print help
        ");
    }

    /// A narrow table wraps its cells at spaces rather than splitting a word,
    /// as termimad does when it narrows a column below its longest word.
    #[test]
    fn test_narrow_table_wraps_cells_at_word_boundaries() {
        let lines = vec![
            "| Symbol | `display.state` | Meaning |",
            "| --- | --- | --- |",
            "| `⊂` | `\"integrated\"` | Content integrated into the default branch via different history |",
            "| `✗` | `\"would_conflict\"` | Merging into the default branch would conflict |",
        ];
        assert_snapshot!(plain(&render_table(&lines, Some(50))), @r#"
        Symbol  display.state           Meaning          
        ────── ──────────────── ──────────────────────── 
        ⊂      "integrated"     Content integrated into  
                                the default branch via   
                                different history        
        ✗      "would_conflict" Merging into the default 
                                branch would conflict
        "#);
    }

    /// A code span a cell wrap falls inside is closed and re-opened, so both
    /// lines keep the code styling.
    #[test]
    fn test_wrap_table_cell_reopens_spans() {
        assert_eq!(
            wrap_table_cell("run `wt config state marker set` now", 12),
            vec!["run `wt`", "`config state`", "`marker set`", "now"]
        );
        assert_eq!(
            wrap_table_cell("**bold words here**", 9),
            vec!["**bold**", "**words**", "**here**"]
        );
    }

    /// A ```json block is highlighted like TOML.
    #[test]
    fn test_render_markdown_in_help_json_code_block() {
        let result = render_markdown_in_help("```json\n{\"ahead\": 3, \"pr\": null}\n```");
        assert_snapshot!(result, @r#"[107m [0m [2m{[0m[2m[32m"ahead"[0m[2m: [0m[2m[33m3[0m[2m, [0m[2m[32m"pr"[0m[2m: [0m[2m[33mnull[0m[2m}[0m"#);
    }
}
