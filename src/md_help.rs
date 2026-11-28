//! Markdown rendering for the terminal: the authored body of `--help` pages,
//! the picker's Summary tab, and the forge text in its `pr` and comments panes.
//!
//! pulldown-cmark parses the CommonMark, so the parser decides what is a
//! paragraph, a list, a code fence, an escape or a hard line break; this module
//! only lays the blocks out. Inline content becomes styled spans, which wrap at
//! spaces ([`wrap_spans`]) and render to ANSI one line at a time.
//!
//! Two dialects differ in two rules. Help is authored Markdown, also published
//! on the docs site: a soft line break is a space, so a paragraph reflows to
//! any width, and code is quoted in the house gutter with syntax highlighting.
//! Forge text is a PR or MR body or comment, shown the way the forge shows it:
//! a soft line break stays a line break, and code renders flush and dim, since
//! the panes are gutter-free.
//!
//! Blank lines between blocks follow the source. A block the author set off
//! with a blank line is set off with one here, and a code block that directly
//! follows the sentence introducing it stays attached to it.
//!
//! A list item's lines hang under its text, a block quote's carry its `> `,
//! and a table is laid out to the width by [`layout_table`].

use std::ops::Range;

use anstyle::{AnsiColor, Color, Effects, Style};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use worktrunk::styling::{
    DEFAULT_HELP_WIDTH, LineFit, LongWords, StyledLine, StyledString, fit_code_lines,
    highlight_code, quote_in_gutter, widest_word, wrap_spans,
};

/// Render authored help Markdown at `width` columns (unwrapped when `None`).
pub(crate) fn render_help_markdown(markdown: &str, width: Option<usize>) -> String {
    Renderer::new(markdown, width, Dialect::Help).render()
}

/// Render a forge body or comment at `width` columns (unwrapped when `None`).
pub(crate) fn render_forge_markdown(markdown: &str, width: Option<usize>) -> String {
    Renderer::new(markdown, width, Dialect::Forge).render()
}

/// Render a table of data — var values, summary subjects, branch names — at the
/// default help width. Cells print as written: they are not Markdown.
pub(crate) fn render_data_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let cell = |text: &str| vec![StyledString::raw(text.replace(['\n', '\r'], " "))];
    let header: Vec<Cell> = headers.iter().map(|h| cell(h)).collect();
    let rows: Vec<Vec<Cell>> = rows
        .iter()
        .map(|row| row.iter().map(|text| cell(text)).collect())
        .collect();
    let lines = layout_table(&header, &rows, &[], DEFAULT_HELP_WIDTH);
    let mut rendered: String = lines.iter().map(|l| l.render() + "\n").collect();
    rendered.truncate(rendered.trim_end_matches('\n').len());
    rendered
}

#[derive(Clone, Copy, PartialEq)]
enum Dialect {
    Help,
    Forge,
}

/// A block container — a list item or a block quote — and the prefix it puts
/// on its first line and on every line after.
struct Container {
    first: String,
    rest: String,
    started: bool,
}

/// Inline content of the block being collected: styled text, or a line break.
enum Inline {
    Span(StyledString),
    Break,
}

type Cell = Vec<StyledString>;

/// A table being collected from parser events.
#[derive(Default)]
struct TableBuilder {
    alignments: Vec<Alignment>,
    header: Vec<Cell>,
    rows: Vec<Vec<Cell>>,
    row: Vec<Cell>,
    cell: Option<Cell>,
}

struct Renderer<'a> {
    source: &'a str,
    /// The width prose and code wrap to; `usize::MAX` when the caller gave
    /// none, so nothing wraps.
    width: usize,
    /// The width tables fit, which falls back to the default help width: an
    /// unfitted table would run as wide as its longest row.
    table_width: usize,
    dialect: Dialect,
    lines: Vec<StyledLine>,
    containers: Vec<Container>,
    /// The next number of each open list; `None` for a bullet list.
    lists: Vec<Option<u64>>,
    inline: Vec<Inline>,
    /// Effects of the open emphasis, strong and strikethrough spans.
    effects: Vec<Effects>,
    /// The style of the heading being collected, which covers its whole text.
    heading: Option<Style>,
    uppercase: bool,
    /// The language and text of the code block being collected.
    code: Option<(String, String)>,
    html: Option<String>,
    table: Option<TableBuilder>,
    blank_pending: bool,
    /// Set by a `<!-- wt list … -->` marker: the captured `wt list` output in
    /// the next code block is chopped to the width like real `wt list`, not
    /// wrapped, which would shear its columns apart.
    chop_next_code: bool,
}

impl<'a> Renderer<'a> {
    fn new(source: &'a str, width: Option<usize>, dialect: Dialect) -> Self {
        Self {
            source,
            width: width.unwrap_or(usize::MAX),
            table_width: width.unwrap_or(DEFAULT_HELP_WIDTH),
            dialect,
            lines: Vec::new(),
            containers: Vec::new(),
            lists: Vec::new(),
            inline: Vec::new(),
            effects: Vec::new(),
            heading: None,
            uppercase: false,
            code: None,
            html: None,
            table: None,
            blank_pending: false,
            chop_next_code: false,
        }
    }

    fn render(mut self) -> String {
        let options =
            Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
        for (event, range) in Parser::new_ext(self.source, options).into_offset_iter() {
            self.event(event, range);
        }
        self.flush_inline();
        self.lines.iter().map(|l| l.render() + "\n").collect()
    }

    fn event(&mut self, event: Event<'_>, range: Range<usize>) {
        match event {
            Event::Start(tag) => self.start(tag, range),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => {
                if let Some((_, code)) = &mut self.code {
                    code.push_str(&text);
                } else if let Some(html) = &mut self.html {
                    html.push_str(&text);
                } else {
                    self.push_text(&text, false);
                }
            }
            Event::Code(text) => {
                self.push_text(&text, true);
            }
            Event::Html(text) => {
                if let Some(html) = &mut self.html {
                    html.push_str(&text);
                }
            }
            Event::InlineHtml(text) => {
                if !text.starts_with("<!--") {
                    self.push_text(&text, false);
                }
            }
            Event::SoftBreak => match self.dialect {
                Dialect::Help => self.push_text(" ", false),
                Dialect::Forge => self.push_inline(Inline::Break),
            },
            Event::HardBreak => self.push_inline(Inline::Break),
            Event::Rule => {
                self.block_start(range.start);
                // With no width to fill, a rule is long enough to read as one.
                let rule_width = match self.width {
                    usize::MAX => 40,
                    _ => self.width.saturating_sub(self.prefix_width()),
                };
                let rule = "─".repeat(rule_width);
                let mut line = StyledLine::new();
                line.push_styled(rule, Style::new().dimmed());
                self.push_block_lines(vec![line]);
            }
            Event::TaskListMarker(done) => {
                self.push_text(if done { "[x] " } else { "[ ] " }, false);
            }
            Event::FootnoteReference(text) | Event::InlineMath(text) | Event::DisplayMath(text) => {
                self.push_text(&text, false);
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>, range: Range<usize>) {
        match tag {
            Tag::Paragraph => self.block_start(range.start),
            Tag::Heading { level, .. } => {
                self.block_start(range.start);
                // H1 UPPERCASE green, H2 bold green, H3 green, H4 and below bold.
                let green = Some(Color::Ansi(AnsiColor::Green));
                self.heading = Some(match level {
                    HeadingLevel::H1 => Style::new().fg_color(green),
                    HeadingLevel::H2 => Style::new().bold().fg_color(green),
                    HeadingLevel::H3 => Style::new().fg_color(green),
                    _ => Style::new().bold(),
                });
                self.uppercase = level == HeadingLevel::H1;
            }
            Tag::CodeBlock(kind) => {
                self.block_start(range.start);
                let language = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_string()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((language, String::new()));
            }
            Tag::HtmlBlock => {
                self.block_start(range.start);
                self.html = Some(String::new());
            }
            Tag::List(start) => {
                self.block_start(range.start);
                self.lists.push(start);
            }
            Tag::Item => {
                self.block_start(range.start);
                let marker = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        *number += 1;
                        format!("{}. ", *number - 1)
                    }
                    _ => "- ".to_string(),
                };
                self.containers.push(Container {
                    rest: " ".repeat(marker.len()),
                    first: marker,
                    started: false,
                });
            }
            Tag::BlockQuote(_) => {
                self.block_start(range.start);
                self.containers.push(Container {
                    first: "> ".into(),
                    rest: "> ".into(),
                    started: false,
                });
            }
            Tag::Table(alignments) => {
                self.block_start(range.start);
                self.table = Some(TableBuilder {
                    alignments,
                    ..TableBuilder::default()
                });
            }
            Tag::TableCell => {
                if let Some(table) = &mut self.table {
                    table.cell = Some(Vec::new());
                }
            }
            Tag::Strong => self.effects.push(Effects::BOLD),
            Tag::Emphasis => self.effects.push(Effects::ITALIC),
            Tag::Strikethrough => self.effects.push(Effects::STRIKETHROUGH),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush_inline();
            }
            TagEnd::Heading(_) => {
                self.flush_inline();
                self.heading = None;
                self.uppercase = false;
            }
            TagEnd::CodeBlock => {
                if let Some((language, code)) = self.code.take() {
                    self.render_code(&language, code.trim_end_matches('\n'));
                }
            }
            TagEnd::HtmlBlock => {
                let html = self.html.take().unwrap_or_default();
                let trimmed = html.trim();
                if let Some(comment) = trimmed.strip_prefix("<!--") {
                    // A docs expansion marker or a note to editors: never shown.
                    let inner = comment.trim_end_matches("-->").trim();
                    self.chop_next_code |= inner.starts_with("wt list");
                } else {
                    for line in trimmed.lines() {
                        self.push_text(line, false);
                        self.push_inline(Inline::Break);
                    }
                    self.flush_inline();
                }
            }
            TagEnd::List(_) => {
                self.flush_inline();
                self.lists.pop();
            }
            TagEnd::Item | TagEnd::BlockQuote(_) => {
                self.flush_inline();
                if let Some(container) = self.containers.last()
                    && !container.started
                {
                    // An empty item still shows its marker.
                    self.push_block_lines(vec![StyledLine::new()]);
                }
                self.containers.pop();
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    let width = self.table_width.saturating_sub(self.prefix_width());
                    let lines = layout_table(&table.header, &table.rows, &table.alignments, width);
                    self.push_block_lines(lines);
                }
            }
            TagEnd::TableHead => {
                if let Some(table) = &mut self.table {
                    table.header = std::mem::take(&mut table.row);
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = &mut self.table {
                    let row = std::mem::take(&mut table.row);
                    table.rows.push(row);
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table
                    && let Some(mut cell) = table.cell.take()
                {
                    colorize_status_symbols(&mut cell);
                    table.row.push(cell);
                }
            }
            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough => {
                self.effects.pop();
            }
            _ => {}
        }
    }

    /// A block starts at `start`: finish any inline text before it (a tight
    /// list item's, ahead of a nested block), and note whether the source sets
    /// it off with a blank line.
    ///
    /// A blank line is one holding only whitespace and block quote markers.
    /// A block that starts on a container's marker line (a list item's first
    /// paragraph) has nothing between it and the container.
    fn block_start(&mut self, start: usize) {
        self.flush_inline();
        let blank = |line: &str| line.chars().all(|c| matches!(c, ' ' | '\t' | '>'));
        let before = &self.source[..start];
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        if line_start > 0 && blank(&before[line_start..]) {
            let previous = &before[..line_start - 1];
            self.blank_pending |= blank(&previous[previous.rfind('\n').map_or(0, |i| i + 1)..]);
        }
    }

    fn push_text(&mut self, text: &str, code: bool) {
        let style = match self.heading {
            Some(heading) => Some(heading),
            None => {
                let mut effects = self.effects.iter().fold(Effects::new(), |a, &e| a | e);
                if code {
                    effects |= Effects::DIMMED;
                }
                (!effects.is_plain()).then(|| Style::new().effects(effects))
            }
        };
        let text = if self.uppercase {
            text.to_uppercase()
        } else {
            text.to_string()
        };
        self.push_inline(Inline::Span(StyledString { text, style }));
    }

    fn push_inline(&mut self, inline: Inline) {
        match self.table.as_mut().and_then(|table| table.cell.as_mut()) {
            Some(cell) => {
                if let Inline::Span(span) = inline {
                    cell.push(span);
                }
            }
            None => self.inline.push(inline),
        }
    }

    /// Lay out the collected inline content: each line wraps to the width
    /// under the containers' prefixes, except a heading's, which never wraps.
    fn flush_inline(&mut self) {
        if self.inline.is_empty() {
            return;
        }
        let mut logical: Vec<Vec<StyledString>> = vec![Vec::new()];
        for inline in std::mem::take(&mut self.inline) {
            match inline {
                Inline::Span(span) => logical.last_mut().expect("starts non-empty").push(span),
                Inline::Break => logical.push(Vec::new()),
            }
        }
        if logical.last().is_some_and(Vec::is_empty) && logical.len() > 1 {
            logical.pop();
        }
        for mut spans in logical {
            colorize_status_symbols(&mut spans);
            let (first, rest) = self.prefixes();
            if self.heading.is_some() {
                // One style covers a heading, so its spans join into one.
                let mut line = first;
                line.push(StyledString {
                    text: spans.iter().map(|span| span.text.as_str()).collect(),
                    style: self.heading,
                });
                self.push_line(line);
            } else {
                for line in wrap_spans(&spans, self.width, &first, &rest, LongWords::Keep) {
                    self.push_line(line);
                }
            }
        }
    }

    fn render_code(&mut self, language: &str, code: &str) {
        let width = self.width.saturating_sub(self.prefix_width());
        let chop = std::mem::take(&mut self.chop_next_code);
        let lines = match self.dialect {
            Dialect::Help => {
                let fit = if chop { LineFit::Chop } else { LineFit::Wrap };
                let width = width.saturating_sub(worktrunk::styling::GUTTER_OVERHEAD);
                quote_in_gutter(fit_code_lines(highlight_code(language, code), width, fit))
            }
            Dialect::Forge => fit_code_lines(highlight_code("", code), width, LineFit::Wrap),
        };
        self.push_block_lines(lines);
    }

    /// The prefixes for the next line and for the lines after it.
    fn prefixes(&self) -> (StyledLine, StyledLine) {
        let mut first = StyledLine::new();
        let mut rest = StyledLine::new();
        for container in &self.containers {
            first.push_raw(if container.started {
                &container.rest
            } else {
                &container.first
            });
            rest.push_raw(&container.rest);
        }
        (first, rest)
    }

    fn prefix_width(&self) -> usize {
        self.containers.iter().map(|c| c.rest.len()).sum()
    }

    /// Push lines laid out without the containers' prefixes: code, tables, rules.
    fn push_block_lines(&mut self, lines: Vec<StyledLine>) {
        for line in lines {
            let (mut prefixed, _) = self.prefixes();
            prefixed.extend(line);
            self.push_line(prefixed);
        }
    }

    fn push_line(&mut self, line: StyledLine) {
        if std::mem::take(&mut self.blank_pending) && !self.lines.is_empty() {
            let (_, mut blank) = self.prefixes();
            blank.trim_end();
            self.lines.push(blank);
        }
        self.lines.push(line);
        for container in &mut self.containers {
            container.started = true;
        }
    }
}

/// Color the status symbols that inline code shows, matching `wt list`:
/// working-tree flags cyan, conflicts red, operations and locks yellow, and a
/// CI legend sample (`#` or `⚠` before its color's name) in that color.
fn colorize_status_symbols(spans: &mut [StyledString]) {
    let code = Some(Style::new().dimmed());
    for i in 0..spans.len() {
        if spans[i].style != code {
            continue;
        }
        let next_word = spans
            .get(i + 1)
            .and_then(|next| next.text.strip_prefix(' '))
            .and_then(|text| text.split(|c: char| !c.is_alphabetic()).next());
        let color = match (spans[i].text.as_str(), next_word) {
            ("+" | "!" | "?", _) => AnsiColor::Cyan,
            ("✘", _) => AnsiColor::Red,
            ("↻" | "✗" | "⊟" | "⊞", _) => AnsiColor::Yellow,
            ("#", Some("green")) => AnsiColor::Green,
            ("#", Some("blue")) => AnsiColor::Blue,
            ("#", Some("red")) => AnsiColor::Red,
            ("#", Some("magenta")) => AnsiColor::Magenta,
            ("#", Some("cyan")) => AnsiColor::Cyan,
            ("#" | "⚠", Some("yellow")) => AnsiColor::Yellow,
            ("#", Some("gray")) => AnsiColor::BrightBlack,
            _ => continue,
        };
        spans[i].style = Some(Style::new().fg_color(Some(Color::Ansi(color))));
    }
}

/// The narrowest a column gets, matching the width of a `───` rule a reader
/// can still see as a column.
const MIN_COLUMN: usize = 3;

/// Lay out a table to `width` columns, borders included.
///
/// A column is as wide as its widest cell when everything fits. Otherwise
/// columns narrow one column at a time, each step taken where it adds the
/// fewest lines to the table, and none below its widest word, so no word
/// breaks and the table fills the width. When even the widest words don't
/// fit side by side, columns whose words fit a fair share keep them, short
/// headers included, and the rest share what is left, breaking only their
/// oversized words.
///
/// Rows start with a space and every cell is followed by one; the header is
/// centered and ruled.
fn layout_table(
    header: &[Cell],
    rows: &[Vec<Cell>],
    alignments: &[Alignment],
    width: usize,
) -> Vec<StyledLine> {
    let columns = header.len().max(1);
    fn cell(row: &[Cell], column: usize) -> &[StyledString] {
        row.get(column).map_or(&[], Vec::as_slice)
    }
    let all_rows = || std::iter::once(header).chain(rows.iter().map(Vec::as_slice));

    let natural: Vec<usize> = (0..columns)
        .map(|c| {
            all_rows()
                .map(|row| cell(row, c).iter().map(StyledString::width).sum::<usize>())
                .max()
                .unwrap_or(0)
                .max(MIN_COLUMN)
        })
        .collect();
    let minimum: Vec<usize> = (0..columns)
        .map(|c| {
            all_rows()
                .map(|row| widest_word(cell(row, c)))
                .max()
                .unwrap_or(0)
                .max(MIN_COLUMN)
                .min(natural[c])
        })
        .collect();
    let budget = width.saturating_sub(columns + 1);
    let widths = if minimum.iter().sum::<usize>() <= budget {
        let cells: Vec<Vec<&[StyledString]>> = (0..columns)
            .map(|c| all_rows().map(|row| cell(row, c)).collect())
            .collect();
        narrow_to_fit(&cells, natural, &minimum, budget)
    } else {
        share_oversized(&minimum, budget)
    };

    let mut lines = row_lines(header, &widths, &[], true);
    let mut rule = StyledLine::new();
    rule.push_raw(" ");
    for &w in &widths {
        rule.push_raw("─".repeat(w));
        rule.push_raw(" ");
    }
    lines.push(rule);
    for row in rows {
        lines.extend(row_lines(row, &widths, alignments, false));
    }
    lines
}

/// Narrow columns from their natural widths until they fit `budget`, never
/// below `minimum`. Each step narrows the column whose narrowing adds the
/// fewest lines to the table (`cells` is each column's cells, header first);
/// on a tie, the one that wraps the fewest cell lines, then the widest.
fn narrow_to_fit(
    cells: &[Vec<&[StyledString]>],
    mut widths: Vec<usize>,
    minimum: &[usize],
    budget: usize,
) -> Vec<usize> {
    let none = StyledLine::new();
    let line_counts = |column: usize, width: usize| -> Vec<usize> {
        cells[column]
            .iter()
            .map(|cell| wrap_spans(cell, width, &none, &none, LongWords::Keep).len())
            .collect()
    };
    let mut counts: Vec<Vec<usize>> = (0..widths.len())
        .map(|c| line_counts(c, widths[c]))
        .collect();
    while widths.iter().sum::<usize>() > budget {
        let Some((column, narrowed)) = (0..widths.len())
            .filter(|&c| widths[c] > minimum[c])
            .map(|c| (c, line_counts(c, widths[c] - 1)))
            .min_by_key(|(c, narrowed)| {
                let height: usize = (0..narrowed.len())
                    .map(|row| {
                        (0..widths.len())
                            .map(|other| {
                                if other == *c {
                                    narrowed[row]
                                } else {
                                    counts[other][row]
                                }
                            })
                            .max()
                            .unwrap_or(1)
                    })
                    .sum();
                let added: usize =
                    narrowed.iter().sum::<usize>() - counts[*c].iter().sum::<usize>();
                (height, added, std::cmp::Reverse(widths[*c]))
            })
        else {
            break;
        };
        widths[column] -= 1;
        counts[column] = narrowed;
    }
    widths
}

/// Give columns whose minimum fits a fair share of `budget` that minimum, and
/// split what remains evenly among the columns that don't fit.
fn share_oversized(minimum: &[usize], budget: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..minimum.len()).collect();
    order.sort_by_key(|&c| minimum[c]);
    let mut widths = vec![0; minimum.len()];
    let mut remaining = budget;
    for (k, &c) in order.iter().enumerate() {
        let left = minimum.len() - k;
        if minimum[c] <= remaining / left {
            widths[c] = minimum[c];
            remaining -= minimum[c];
            continue;
        }
        for (j, &c) in order[k..].iter().enumerate() {
            widths[c] = (remaining / left + usize::from(j < remaining % left)).max(1);
        }
        break;
    }
    widths
}

fn row_lines(
    row: &[Cell],
    widths: &[usize],
    alignments: &[Alignment],
    centered: bool,
) -> Vec<StyledLine> {
    let none = StyledLine::new();
    let wrapped: Vec<Vec<StyledLine>> = widths
        .iter()
        .enumerate()
        .map(|(c, &w)| {
            let cell = row.get(c).map_or(&[][..], Vec::as_slice);
            wrap_spans(cell, w, &none, &none, LongWords::Break)
        })
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
    (0..height)
        .map(|i| {
            let mut line = StyledLine::new();
            line.push_raw(" ");
            for (c, &w) in widths.iter().enumerate() {
                let piece = wrapped[c].get(i).cloned().unwrap_or_default();
                let pad = w.saturating_sub(piece.width());
                let left = match (centered, alignments.get(c)) {
                    (true, _) | (false, Some(Alignment::Center)) => pad / 2,
                    (false, Some(Alignment::Right)) => pad,
                    _ => 0,
                };
                line.push_raw(" ".repeat(left));
                line.extend(piece);
                line.push_raw(" ".repeat(pad - left + 1));
            }
            line
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use ansi_str::AnsiStr;
    use insta::assert_snapshot;

    use super::*;

    fn plain(rendered: &str) -> String {
        rendered.ansi_strip().into_owned()
    }

    fn help(markdown: &str) -> String {
        render_help_markdown(markdown, None)
    }

    #[test]
    fn test_headers() {
        // H1: UPPERCASE green, H2: bold green, H3: green, H4: bold
        assert_snapshot!(help("# Title\n## Section\n### Subsection\n#### Nested"), @"
        [32mTITLE[0m
        [1m[32mSection[0m
        [32mSubsection[0m
        [1mNested[0m
        ");
    }

    /// Inline `code` and links in headers take the header's own style.
    #[test]
    fn test_header_inline_code() {
        assert_snapshot!(help("### `--stage`\n#### Run `wt merge`\n## See [the docs](/x/)"), @"
        [32m--stage[0m
        [1mRun wt merge[0m
        [1m[32mSee the docs[0m
        ");
    }

    #[test]
    fn test_inline_styles() {
        assert_snapshot!(
            help("Use `wt hook`, **bold `code`**, *local* and [a link](/x/)."),
            @"Use [2mwt hook[0m, [1mbold [0m[1m[2mcode[0m, [3mlocal[0m and a link."
        );
    }

    #[test]
    fn test_horizontal_rule() {
        assert_snapshot!(help("before\n\n---\n\n## Section"), @"
        before

        [2m────────────────────────────────────────[0m

        [1m[32mSection[0m
        ");
    }

    /// A code block follows its introducing sentence without a blank line
    /// when the source has none.
    #[test]
    fn test_code_block_spacing_follows_source() {
        assert_snapshot!(help("Run:\n```\ncode here\n```\nafter\n\n```toml\nkey = 1\n```"), @"
        Run:
        [107m [0m [2mcode here[0m
        after

        [107m [0m [2mkey = [0m[2m[33m1[0m
        ");
    }

    #[test]
    fn test_html_comment_is_hidden() {
        assert_snapshot!(help("<!-- comment -->\nvisible"), @"visible");
    }

    /// A `<!-- wt list -->` marker chops the captured table after it.
    #[test]
    fn test_wt_list_marker_chops_the_next_block() {
        let markdown = "<!-- wt list -->\n```console\n$ wt list\n  Branch  Status  a very long row of captured output\n```\n```console\n$ echo one two three four five six seven\n```";
        assert_snapshot!(plain(&render_help_markdown(markdown, Some(30))), @"
        wt list
          Branch  Status  a very lo…
        echo one two three four five
        ↪ six seven
        ");
    }

    #[test]
    fn test_html_comment_inside_a_code_block_is_content() {
        // Forge markdown can contain fenced HTML samples. A comment inside the
        // fence is content even when it matches a docs expansion marker.
        assert_snapshot!(render_forge_markdown("```html\n<!-- wt list -->\n<p>body</p>\n```", None), @"
        [2m<!-- wt list -->[0m
        [2m<p>body</p>[0m
        ");
    }

    #[test]
    fn test_unterminated_fence_still_renders_its_content() {
        // A PR description or comment can open a fence and never close it.
        assert_snapshot!(render_forge_markdown("before\n```sh\nwt list\nwt merge", None), @"
        before
        [2mwt list[0m
        [2mwt merge[0m
        ");
        assert_snapshot!(help("before\n```\ncode here"), @"
        before
        [107m [0m [2mcode here[0m
        ");
    }

    /// A paragraph hard-wrapped in the source reflows as one block.
    #[test]
    fn test_hard_wrapped_paragraph_reflows() {
        let markdown = "The last subcolumn shows the branch's marker, set with\n`wt config state marker set` — usually an\nemoji saying what the branch is for.\n\nNext paragraph.";
        assert_snapshot!(plain(&render_help_markdown(markdown, Some(60))), @"
        The last subcolumn shows the branch's marker, set with wt
        config state marker set — usually an emoji saying what the
        branch is for.

        Next paragraph.
        ");
    }

    /// A backslash at a line's end is a hard break, even in help.
    #[test]
    fn test_backslash_hard_break() {
        assert_snapshot!(plain(&help("Docs: https://worktrunk.dev\\\nGitHub: https://github.com/max-sixty/worktrunk")), @"
        Docs: https://worktrunk.dev
        GitHub: https://github.com/max-sixty/worktrunk
        ");
    }

    /// Lists hang their lines under the item's text, at any marker width,
    /// including `1)` ordered lists.
    #[test]
    fn test_lists_hang_under_their_text() {
        let markdown = "- `{{ owner }}` — primary remote owner path (may include\n  subgroups like `group/subgroup`)\n- `{{ repo }}` — directory name\n\n1) First step that is long enough to wrap\n2) Second\n   - nested item";
        assert_snapshot!(plain(&render_help_markdown(markdown, Some(40))), @"
        - {{ owner }} — primary remote owner
          path (may include subgroups like
          group/subgroup)
        - {{ repo }} — directory name

        1. First step that is long enough to
           wrap
        2. Second
           - nested item
        ");
    }

    /// A tilde fence is a code block: its lines stay as written.
    #[test]
    fn test_tilde_fence_is_code() {
        assert_snapshot!(plain(&render_forge_markdown("Example:\n~~~\nlet a = 1;\nlet b = 2;\n~~~", None)), @"
        Example:
        let a = 1;
        let b = 2;
        ");
    }

    /// Backslash escapes are the parser's: `\*` is an asterisk, not emphasis.
    #[test]
    fn test_escapes() {
        assert_snapshot!(plain(&help(r"Match \*.rs files with \`glob\`")), @"Match *.rs files with `glob`");
    }

    /// Forge text keeps each source line, as the forge shows a comment.
    #[test]
    fn test_forge_keeps_source_lines() {
        assert_snapshot!(plain(&render_forge_markdown("first line\nsecond line", Some(80))), @"
        first line
        second line
        ");
    }

    #[test]
    fn test_block_quote() {
        assert_snapshot!(plain(&render_forge_markdown("> quoted text that wraps around\n>\n> second", Some(20))), @"
        > quoted text that
        > wraps around
        >
        > second
        ");
    }

    #[test]
    fn test_table() {
        assert_snapshot!(help("| A | B |\n| --- | --- |\n| 1 | 2 |"), @"
         A   B  
        ─── ─── 
        1   2
        ");
    }

    #[test]
    fn test_table_escaped_pipe() {
        assert_snapshot!(help("| Category | Symbol | Meaning |\n| --- | --- | --- |\n| Remote | `\\|` | In sync |"), @"
        Category Symbol Meaning 
        ──────── ────── ─────── 
        Remote   [2m|[0m      In sync
        ");
    }

    #[test]
    fn test_table_uneven_columns() {
        assert_snapshot!(help("| A | B | C |\n| --- | --- | --- |\n| 1 | 2 |"), @"
         A   B   C  
        ─── ─── ─── 
        1   2
        ");
    }

    /// A ragged row with more cells than the header renders; GFM drops the
    /// extra cells.
    #[test]
    fn test_table_ragged_narrow_does_not_panic() {
        let markdown =
            "| Key | Value |\n| --- | --- |\n| alpha | beta | gamma | delta | epsilon | zeta |";
        for width in [16, 20, 24] {
            assert!(!render_help_markdown(markdown, Some(width)).is_empty());
        }
    }

    /// An escaped backtick in a forge table cell stays in its cell; the next
    /// cell's text stays under its own header.
    #[test]
    fn test_forge_table_escaped_backtick() {
        let markdown = "| Name | Verdict |\n| --- | --- |\n| uses \\` tick | nice |";
        assert_snapshot!(plain(&render_forge_markdown(markdown, Some(20))), @"
           Name    Verdict 
        ────────── ─────── 
        uses `     nice    
        tick
        ");
    }

    /// A table too wide for the terminal fills the width, and narrows where
    /// that wraps the fewest lines: one cell wraps, and the cells beside it
    /// stay whole. (The `wt hook` operations table, which once left 11
    /// columns unused at 80 and wrapped three cells.)
    #[test]
    fn test_table_fills_the_width() {
        let markdown = "| Operation | Bare vars | `base` | `target` |\n|---|---|---|---|\n| switch/create | destination | where you came from | = bare vars |\n| commit (during merge/squash) | worktree being squashed | unset | integration target |\n| merge | feature being merged | unset | merge target |\n| remove | branch being removed | unset | where you end up |";
        let rendered = plain(&render_help_markdown(markdown, Some(80)));
        assert_snapshot!(rendered, @"
           Operation           Bare vars               base               target       
        ─────────────── ─────────────────────── ─────────────────── ────────────────── 
        switch/create   destination             where you came from = bare vars        
        commit (during  worktree being squashed unset               integration target 
        merge/squash)                                                                  
        merge           feature being merged    unset               merge target       
        remove          branch being removed    unset               where you end up
        ");
        assert!(rendered.lines().all(|line| line.chars().count() <= 80));
        assert_eq!(rendered.lines().nth(1).unwrap().chars().count(), 80);
    }

    /// When the widest words can't fit side by side, short columns and their
    /// headers stay whole and the oversized column breaks its long words,
    /// after punctuation where it can.
    #[test]
    fn test_table_breaks_only_oversized_words() {
        let markdown = "| Symbol | JSON | Meaning |\n| --- | --- | --- |\n| `✘` | `worktree.changes.conflicted` | Merge conflicts |";
        assert_snapshot!(plain(&render_help_markdown(markdown, Some(36))), @"
        Symbol       JSON         Meaning  
        ────── ───────────────── ───────── 
        ✘      worktree.changes. Merge     
               conflicted        conflicts
        ");
    }

    #[test]
    fn test_render_data_table_basic() {
        let rows = vec![
            vec!["Alice".into(), "42".into()],
            vec!["Bob".into(), "7".into()],
        ];
        assert_snapshot!(render_data_table(&["Name", "Score"], &rows), @"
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
        assert_snapshot!(render_data_table(&["K", "V"], &rows), @r"
            K             V          
        ───────── ────────────────── 
        a|b       x *y* `z` \ [l](u) 
        two lines ok
        ");
    }

    #[test]
    fn test_render_data_table_empty_rows() {
        assert_snapshot!(render_data_table(&["A", "B"], &[]), @"
         A   B  
        ─── ───
        ");
    }

    #[test]
    fn test_colorize_status_symbols() {
        assert_snapshot!(
            help("`+` staged, `✘` conflicts, `↻` rebase, `#` green, `#` red, `#` magenta, `^` main"),
            @"[36m+[0m staged, [31m✘[0m conflicts, [33m↻[0m rebase, [32m#[0m green, [31m#[0m red, [35m#[0m magenta, [2m^[0m main"
        );
    }

    /// Code wraps at the width the caller gives, not the terminal's: the
    /// picker's panes are narrower than the terminal.
    #[test]
    fn test_code_wraps_at_the_callers_width() {
        let markdown = "```json\n{\"forge\": {\"url\": \"https://github.com/org/repo\", \"provider\": \"github\"}}\n```";
        for rendered in [
            render_help_markdown(markdown, Some(40)),
            render_forge_markdown(markdown, Some(40)),
        ] {
            assert!(
                plain(&rendered)
                    .lines()
                    .all(|line| line.chars().count() <= 40),
                "{rendered}"
            );
        }
    }

    /// A ```json block is highlighted, keys plain like TOML's.
    #[test]
    fn test_json_code_block() {
        assert_snapshot!(help("```json\n{\"ahead\": 3, \"pr\": null}\n```"), @r#"[107m [0m [2m{"ahead": [0m[2m[33m3[0m[2m, "pr": [0m[2m[33mnull[0m[2m}[0m"#);
    }
}
