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
    BreakPolicy, DEFAULT_HELP_WIDTH, LineFit, LongWords, Prepared, StyledLine, StyledString,
    fit_code_lines, highlight_code, quote_in_gutter, wrap_spans,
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
    let cell = |text: &str| vec![StyledString::raw(text.replace(['\n', '\r', '\t'], " "))];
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
    /// Blank lines to emit before the next line, and their prefix.
    blank: Option<(usize, StyledLine)>,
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
            blank: None,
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
                    // Indentation inside an HTML block arrives as text.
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
            // Footnotes and math are off in the parser's options.
            _ => {}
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
                    self.render_code(&language, &code);
                }
            }
            TagEnd::HtmlBlock => {
                // Comments are docs expansion markers or notes to editors,
                // such as a PR template's prompts, even inside `<details>`:
                // they never show. The rest prints as its source. A `<!--`
                // inside a quoted attribute reads as a comment too.
                let html = self.html.take().unwrap_or_default();
                let mut visible = String::new();
                let mut rest = html.as_str();
                while let Some(start) = rest.find("<!--") {
                    visible.push_str(&rest[..start]);
                    let inner = &rest[start + 4..];
                    let end = inner.find("-->").unwrap_or(inner.len());
                    self.chop_next_code |= inner[..end].trim().starts_with("wt list");
                    rest = inner.get(end + 3..).unwrap_or("");
                }
                visible.push_str(rest);
                let visible = visible.trim_end_matches(['\n', '\r']);
                if !visible.trim().is_empty() {
                    for line in visible.split('\n') {
                        self.push_text(line.trim_end_matches('\r'), false);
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
    /// list item's, ahead of a nested block), and note the blank lines the
    /// source sets it off with — all of them in forge text, one in help. They
    /// take the prefixes of the containers around the block, not a container
    /// it opens.
    ///
    /// A blank line is one holding only whitespace and block quote markers.
    /// A block that starts on a container's marker line (a list item's first
    /// paragraph) has nothing between it and the container.
    fn block_start(&mut self, start: usize) {
        self.flush_inline();
        let blank = |line: &str| line.chars().all(|c| matches!(c, ' ' | '\t' | '\r' | '>'));
        let before = &self.source[..start];
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        if line_start == 0 || !blank(&before[line_start..]) {
            return;
        }
        let count = before[..line_start - 1]
            .rsplit('\n')
            .take_while(|line| blank(line))
            .count();
        let count = match self.dialect {
            Dialect::Help => count.min(1),
            Dialect::Forge => count,
        };
        if count > 0 && self.blank.is_none() {
            let (_, mut prefix) = self.prefixes();
            prefix.trim_end();
            self.blank = Some((count, prefix));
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
        let breaks = if code {
            BreakPolicy::Code
        } else {
            BreakPolicy::Text
        };
        self.push_inline(Inline::Span(
            StyledString::new(text, style).breaking(breaks),
        ));
    }

    fn push_inline(&mut self, inline: Inline) {
        match self.table.as_mut().and_then(|table| table.cell.as_mut()) {
            Some(cell) => {
                // A tab in a cell reads as a space, as the forge shows it: a
                // tab stop would fall where the terminal puts it, not the cell.
                if let Inline::Span(mut span) = inline {
                    span.text = span.text.replace('\t', " ");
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
                line.push(StyledString::new(
                    spans
                        .iter()
                        .map(|span| span.text.as_str())
                        .collect::<String>(),
                    self.heading,
                ));
                self.push_line(line);
            } else {
                for line in wrap_spans(&spans, self.width, &first, &rest, LongWords::Keep) {
                    self.push_line(line);
                }
            }
        }
    }

    /// Help code fits as [`LineFit::Keep`] says (or is chopped, after a
    /// `<!-- wt list -->` marker). A picker pane can't wrap a long line
    /// itself, so forge code is text there, wrapping behind a dim `↪`.
    fn render_code(&mut self, language: &str, code: &str) {
        let width = self.width.saturating_sub(self.prefix_width());
        let chop = std::mem::take(&mut self.chop_next_code);
        let lines = match self.dialect {
            Dialect::Help => {
                let fit = if chop { LineFit::Chop } else { LineFit::Keep };
                let width = width.saturating_sub(worktrunk::styling::GUTTER_OVERHEAD);
                quote_in_gutter(fit_code_lines(highlight_code(language, code), width, fit))
            }
            Dialect::Forge => fit_code_lines(highlight_code("", code), width, LineFit::Keep),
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
        if let Some((count, prefix)) = self.blank.take()
            && !self.lines.is_empty()
        {
            self.lines.extend(std::iter::repeat_n(prefix, count));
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

/// What a broken word costs, in lines: a table breaks a word only where that
/// saves more lines than this.
const BROKEN_WORD_COST: usize = 3;

/// Lay out a table to `width` columns, borders included.
///
/// A column is as wide as its widest cell when everything fits. Otherwise
/// [`fit_columns`] picks the widths. Rows start with a space and every cell is
/// followed by one; the header is centered and ruled.
fn layout_table(
    header: &[Cell],
    rows: &[Vec<Cell>],
    alignments: &[Alignment],
    width: usize,
) -> Vec<StyledLine> {
    let columns = header.len().max(1);
    let all_rows: Vec<&[Cell]> = std::iter::once(header)
        .chain(rows.iter().map(Vec::as_slice))
        .collect();
    let cells: Vec<Vec<Prepared>> = (0..columns)
        .map(|c| {
            all_rows
                .iter()
                .map(|row| Prepared::new(row.get(c).map_or(&[], Vec::as_slice)))
                .collect()
        })
        .collect();
    let natural: Vec<usize> = (0..columns)
        .map(|c| {
            all_rows
                .iter()
                .map(|row| {
                    row.get(c)
                        .map_or(0, |cell| cell.iter().map(StyledString::width).sum())
                })
                .max()
                .unwrap_or(0)
                .max(MIN_COLUMN)
        })
        .collect();
    let budget = width.saturating_sub(columns + 1);
    let widths = if natural.iter().sum::<usize>() <= budget {
        natural
    } else {
        fit_columns(&cells, &natural, budget).0
    };

    let mut lines = Vec::new();
    for (r, _) in all_rows.iter().enumerate() {
        let column_cells: Vec<&Prepared> = cells.iter().map(|column| &column[r]).collect();
        let centered = r == 0;
        lines.extend(row_lines(&column_cells, &widths, alignments, centered));
        if r == 0 {
            let mut rule = StyledLine::new();
            rule.push_raw(" ");
            for &w in &widths {
                rule.push_raw("─".repeat(w));
                rule.push_raw(" ");
            }
            lines.push(rule);
        }
    }
    lines
}

/// A column's cells laid out at one width.
struct ColumnLayout {
    /// Each row's line count, header first.
    lines: Vec<usize>,
    broken_words: usize,
    span_breaks: usize,
}

/// Choose column widths that sum to `budget`: the fewest lines in the table,
/// counting each broken word as [`BROKEN_WORD_COST`] lines, then the fewest
/// breaks inside inline code, then the fewest wrapped cell lines.
///
/// A word breaks only when the widest words can't all fit side by side: each
/// column is at least as wide as its widest word when those floors fit
/// together, so a code name is never split to save lines of prose. When they
/// don't, only an oversized word (wider than an even share of the budget) may
/// break, and a column is at least as wide as its widest other word.
///
/// This is a local search. Widths start from each column's natural width,
/// capped to what the budget allows, narrowing the widest until they sum to
/// the budget. Then the best single move, of any amount of width from one
/// column to another, repeats while it lowers the cost. Where words may
/// break, it can miss an allocation that needs width from two columns at
/// once, such as one that keeps a long word whole when no single column can
/// give up that much without a cost of its own. Each column is laid out at
/// most once per width, and only at widths within the budget; the count of
/// layouts is returned too.
fn fit_columns(cells: &[Vec<Prepared>], natural: &[usize], budget: usize) -> (Vec<usize>, usize) {
    let columns = cells.len();
    let floors = |limit: usize| -> Vec<usize> {
        (0..columns)
            .map(|c| {
                cells[c]
                    .iter()
                    .map(|cell| cell.widest_word_within(limit))
                    .max()
                    .unwrap_or(0)
                    .max(MIN_COLUMN)
                    .min(natural[c])
            })
            .collect()
    };
    let lo = [floors(usize::MAX), floors(budget / columns.max(1))]
        .into_iter()
        .find(|lo| lo.iter().sum::<usize>() <= budget)
        .unwrap_or_else(|| natural.iter().map(|&n| n.min(MIN_COLUMN)).collect());
    let lo_sum: usize = lo.iter().sum();
    let hi: Vec<usize> = if lo_sum >= budget {
        lo.clone()
    } else {
        (0..columns)
            .map(|c| natural[c].min(budget - (lo_sum - lo[c])))
            .collect()
    };
    // The width is a hard limit: with too many columns for three each, a
    // column may narrow to one.
    let floor = if lo_sum > budget {
        vec![1; columns]
    } else {
        lo.clone()
    };
    let mut widths = hi.clone();
    while widths.iter().sum::<usize>() > budget {
        let Some(widest) = (0..columns)
            .filter(|&c| widths[c] > floor[c])
            .max_by_key(|&c| (widths[c], std::cmp::Reverse(c)))
        else {
            break;
        };
        widths[widest] -= 1;
    }
    if lo_sum >= budget {
        return (widths, 0);
    }

    let mut costs = TableCost {
        cells,
        layouts: std::collections::HashMap::new(),
    };
    let mut current = costs.cost(&widths);
    loop {
        let mut best: Option<(Vec<usize>, Cost)> = None;
        for from in 0..columns {
            for to in (0..columns).filter(|&to| to != from) {
                let most = (widths[from] - lo[from]).min(hi[to] - widths[to]);
                for step in 1..=most {
                    let mut candidate = widths.clone();
                    candidate[from] -= step;
                    candidate[to] += step;
                    let candidate_cost = costs.cost(&candidate);
                    if candidate_cost < best.as_ref().map_or(current, |(_, cost)| *cost) {
                        best = Some((candidate, candidate_cost));
                    }
                }
            }
        }
        let Some((better, better_cost)) = best else {
            break;
        };
        widths = better;
        current = better_cost;
    }
    (widths, costs.layouts.len())
}

/// Lines (with broken words), then breaks inside inline code, then wrapped
/// cell lines; see [`TableCost::cost`].
type Cost = (usize, usize, usize);

/// The cost of a table's column widths, measuring each column at most once
/// per width; a measure counts the layout's lines without building them.
struct TableCost<'a> {
    cells: &'a [Vec<Prepared>],
    layouts: std::collections::HashMap<(usize, usize), ColumnLayout>,
}

impl TableCost<'_> {
    /// Column `c` laid out at width `w`, from the cache.
    fn layout(&mut self, c: usize, w: usize) -> &ColumnLayout {
        let cells = self.cells;
        self.layouts.entry((c, w)).or_insert_with(|| {
            let measured: Vec<_> = cells[c]
                .iter()
                .map(|cell| cell.measure(w, LongWords::Break))
                .collect();
            ColumnLayout {
                lines: measured.iter().map(|m| m.lines).collect(),
                broken_words: measured.iter().map(|m| m.broken_words).sum(),
                span_breaks: measured.iter().map(|m| m.span_breaks).sum(),
            }
        })
    }

    /// Lines in the table, plus [`BROKEN_WORD_COST`] per broken word; then
    /// breaks inside inline code; then the lines of all cells, so a cell
    /// beside a taller one stays whole when it can.
    fn cost(&mut self, widths: &[usize]) -> Cost {
        for (c, &w) in widths.iter().enumerate() {
            self.layout(c, w);
        }
        let columns: Vec<&ColumnLayout> = widths
            .iter()
            .enumerate()
            .map(|(c, &w)| &self.layouts[&(c, w)])
            .collect();
        let rows = self.cells[0].len();
        let height: usize = (0..rows)
            .map(|r| columns.iter().map(|col| col.lines[r]).max().unwrap_or(1))
            .sum();
        let broken: usize = columns.iter().map(|col| col.broken_words).sum();
        let span_breaks = columns.iter().map(|col| col.span_breaks).sum();
        let cell_lines = columns.iter().flat_map(|col| &col.lines).sum();
        (height + BROKEN_WORD_COST * broken, span_breaks, cell_lines)
    }
}

fn row_lines(
    cells: &[&Prepared],
    widths: &[usize],
    alignments: &[Alignment],
    centered: bool,
) -> Vec<StyledLine> {
    let none = StyledLine::new();
    let wrapped: Vec<Vec<StyledLine>> = cells
        .iter()
        .zip(widths)
        .map(|(cell, &w)| cell.layout(w, &none, &none, LongWords::Break))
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
        echo one two three four five six seven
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

    /// Help code shows whole, tabs kept. A forge pane can't wrap a line
    /// itself, so its code wraps at the pane's width (not the terminal's),
    /// each continuation marked.
    #[test]
    fn test_code_whole_in_help_wrapped_in_a_pane() {
        let markdown = "```json\n{\"forge\": {\"url\": \"https://github.com/org/repo\",\t\"provider\": \"github\"}}\n```";
        let help = plain(&render_help_markdown(markdown, Some(40)));
        assert_eq!(help.lines().count(), 1, "{help}");
        assert!(help.contains(",\t\"provider\""), "{help}");
        let pane = plain(&render_forge_markdown(
            &markdown.replace('\t', " "),
            Some(40),
        ));
        assert!(
            pane.lines().all(|line| line.chars().count() <= 40),
            "{pane}"
        );
        assert!(
            pane.lines().nth(1).is_some_and(|l| l.starts_with("↪ ")),
            "{pane}"
        );
    }

    /// HTML comments disappear and the content around them stays: text after a
    /// comment shows, and a comment after other HTML doesn't print.
    #[test]
    fn test_forge_html_comments() {
        assert_snapshot!(plain(&render_forge_markdown("<!-- notes -->Visible part", Some(80))), @"Visible part");
        assert_snapshot!(plain(&render_forge_markdown("<div>Visible</div>\n<!-- hidden -->\n\nafter", Some(80))), @"
        <div>Visible</div>

        after
        ");
    }

    /// Forge panes keep every source line: CRLF separators, runs of blank
    /// lines, blank lines at the end of a fence, and a blank line before a
    /// quote that stays outside it.
    #[test]
    fn test_forge_keeps_every_source_line() {
        assert_snapshot!(plain(&render_forge_markdown("before\r\n\r\nafter", Some(80))), @"
        before

        after
        ");
        assert_snapshot!(plain(&render_forge_markdown("one\n\n\n\ntwo", Some(80))), @"
        one



        two
        ");
        assert_snapshot!(plain(&render_forge_markdown("```\ncode\n\n\n```\nafter", Some(80))), @"
        code


        after
        ");
        assert_snapshot!(plain(&render_forge_markdown("para\n\n> quote", Some(80))), @"
        para

        > quote
        ");
    }

    /// Text without spaces breaks where Unicode allows: a Japanese sentence
    /// fits a narrow pane.
    #[test]
    fn test_japanese_wraps_in_a_narrow_pane() {
        let rendered = plain(&render_forge_markdown(
            "日本語の文章を正しく折り返すことができるか確認します。",
            Some(22),
        ));
        assert!(rendered.lines().count() > 1, "{rendered}");
        assert!(
            rendered
                .lines()
                .all(|l| unicode_width::UnicodeWidthStr::width(l) <= 22),
            "{rendered}"
        );
    }

    /// The fitter lays out each column at most once per width within the
    /// budget, so a long cell costs no more than a short one: a 2.1 KB cell at
    /// 60 columns once took a layout per column of its natural width.
    #[test]
    fn test_table_fitting_work_is_bounded_by_the_width() {
        // Both columns are wider than the budget, so the search moves width
        // between them; each still lays out at most once per width.
        let long = "word ".repeat(420);
        let medium = "term ".repeat(60);
        let cells: Vec<Vec<Prepared>> = [
            vec!["Key", medium.as_str(), "b"],
            vec!["Value", long.as_str(), "short"],
        ]
        .iter()
        .map(|column| {
            column
                .iter()
                .map(|text| Prepared::new(&[StyledString::raw(*text)]))
                .collect()
        })
        .collect();
        let natural = [medium.len(), long.len()];
        let (widths, layouts) = fit_columns(&cells, &natural, 57);
        assert_eq!(widths.iter().sum::<usize>(), 57);
        assert!(widths.iter().all(|&w| w > 3), "{widths:?}");
        assert!(layouts <= 2 * 57, "{layouts} layouts");
    }

    /// A PR body's inline HTML, rules, task lists, strikethrough, indented
    /// code, an empty list item, and right-aligned table columns
    /// render the way the forge shows them; inline comments vanish.
    #[test]
    fn test_forge_pr_body() {
        let body = "Press <kbd>Ctrl</kbd>-C<!-- reviewers: try it -->.\n\n---\n\n- [x] tests\n- [ ] ~~docs~~\n-\n\n    cargo test --release\n\n| Case | ms |\n|---|---:|\n| cold | 120 |\n| warm | 8 |";
        let rendered = render_forge_markdown(body, Some(30));
        let strike = Style::new().strikethrough();
        let dim = Style::new().dimmed();
        assert!(
            rendered.contains(&format!("{strike}docs{strike:#}")),
            "{rendered:?}"
        );
        assert!(
            rendered.contains(&format!("{dim}cargo test --release{dim:#}")),
            "{rendered:?}"
        );
        assert_snapshot!(plain(&rendered), @"
        Press <kbd>Ctrl</kbd>-C.

        ──────────────────────────────

        - [x] tests
        - [ ] docs
        - 

        cargo test --release

         Case ms  
         ──── ─── 
         cold 120 
         warm   8
        ");
    }

    /// With more columns than the pane has room for one each, every column
    /// still gets one, and the table still renders.
    #[test]
    fn test_table_with_too_many_columns_for_the_pane() {
        let header = (1..=11)
            .map(|i| format!("c{i}"))
            .collect::<Vec<_>>()
            .join(" | ");
        let rule = ["---"; 11].join("|");
        let row = ["x"; 11].join(" | ");
        let markdown = format!("| {header} |\n|{rule}|\n| {row} |");
        let rendered = plain(&render_forge_markdown(&markdown, Some(18)));
        let rule = rendered.lines().find(|l| l.contains('─')).expect("a rule");
        assert_eq!(rule.split_whitespace().collect::<Vec<_>>(), vec!["─"; 11]);
        let row = rendered.lines().last().expect("a row");
        assert_eq!(row.split_whitespace().collect::<Vec<_>>(), vec!["x"; 11]);
    }

    /// Indentation inside an HTML block is part of its source: an indented
    /// comment between paragraphs leaves one blank line, as an unindented one
    /// does, and a tab-indented `<pre>` in a list keeps its code's indent.
    #[test]
    fn test_forge_html_keeps_its_indentation() {
        let comment = plain(&render_forge_markdown(
            "a\n\n  <!-- hide -->\n\nb",
            Some(80),
        ));
        assert_eq!(comment, "a\n\nb\n");
        let pre = plain(&render_forge_markdown(
            "- item\n\n\t<pre>\n\t  code line\n\t</pre>",
            Some(80),
        ));
        assert_eq!(pre, "- item\n\n    <pre>\n      code line\n    </pre>\n");
    }

    /// Leading spaces in a cell's inline code can fill its column before the
    /// word starts; the word then starts on the next line, inside the pane.
    #[test]
    fn test_table_cell_leading_spaces_stay_in_the_pane() {
        let words = ["some words in the cell here"; 4].join(" | ");
        let markdown = format!(
            "| h0 | h1 | h2 | h3 | h4 |\n|---|---|---|---|---|\n| `   abcdefghij` | {words} |"
        );
        let rendered = plain(&render_forge_markdown(&markdown, Some(30)));
        assert!(
            rendered.lines().all(|line| line.chars().count() <= 30),
            "{rendered}"
        );
    }

    /// The pane's width is a hard limit: an 11-column benchmark table from a
    /// PR body fits a 38-column pane, every column shown, by narrowing
    /// columns below three where it must.
    #[test]
    fn test_table_never_exceeds_a_narrow_pane() {
        let markdown = "| num_training_steps | batch_size | seq_len | is_cuda | is_half | Time per batch (eager - s) | Time per batch (sdpa - s) | Speedup (%) | Eager peak mem (MB) | sdpa peak mem (MB) | Mem saving (%) |\n|---|---|---|---|---|---|---|---|---|---|---|\n| 100 | 2 | 32 | True | True | 0.0314 | 0.024 | 30.2028 | 249.684 | 249.684 | 0.0 |\n| 100 | 2 | 256 | True | True | 0.03 | 0.024 | 26.7504 | 299.593 | 277.243 | 8.061 |";
        let rendered = plain(&render_forge_markdown(markdown, Some(38)));
        assert!(
            rendered.lines().all(|line| line.chars().count() <= 38),
            "{rendered}"
        );
        assert_eq!(
            rendered
                .lines()
                .find(|l| l.contains('─'))
                .map(|rule| rule.split_whitespace().count()),
            Some(11),
            "{rendered}"
        );
    }

    /// A code name stays whole when every column's widest word fits side by
    /// side, rather than split to save lines of prose, even where keeping it
    /// takes width from two columns at once.
    #[test]
    fn test_table_keeps_code_names_whole_when_they_fit() {
        let hooks = "| Aspect | Project hooks | User hooks |\n|--------|--------------|------------|\n| Location | `.config/wt.toml` | `~/.config/worktrunk/config.toml` |\n| Scope | Single repository | All repositories (or [per-project](/config/#user-project-specific-settings)) |\n| Approval | Required | Not required |\n| Execution order | `pre-*`: after user hooks. `post-*`: alongside them | `pre-*`: first. `post-*`: alongside project hooks |";
        let files = "| File | Location | Contains | Committed & shared |\n|------|----------|----------|--------------------|\n| **User config** | `~/.config/worktrunk/config.toml` | Worktree path template, LLM commit configs, etc | ✗ |\n| **Project config** | `.config/wt.toml` | Project hooks, dev server URL | ✓ |";
        let variables = "| Kind | Variable | Description |\n|---|---|---|\n| active | `{{ short_commit }}` | Branch HEAD SHA, abbreviated per `core.abbrev` |\n| operation | `{{ base_worktree_path }}` | Base worktree path |\n| | `{{ target_worktree_path }}` | Target worktree path (when target has a worktree) |\n| | `{{ pr_number }}` | PR/MR number (switch and create hooks; when switching via `pr:N` / `mr:N`) |\n| repo | `{{ primary_worktree_path }}` | Primary worktree path |\n| | `{{ remote_repo }}` | Repository name from the primary remote URL, without `.git` |";
        for (markdown, width, name) in [
            (hooks, 59, "~/.config/worktrunk/config.toml"),
            (files, 70, "~/.config/worktrunk/config.toml"),
            (variables, 60, "{{ base_worktree_path }}"),
            (variables, 60, "{{ primary_worktree_path }}"),
        ] {
            let rendered = plain(&render_help_markdown(markdown, Some(width)));
            assert!(rendered.contains(name), "at {width}:\n{rendered}");
        }
    }

    /// A help example keeps its code whole; a comment after code wraps at
    /// its column, and one on a line of its own stays whole. A console
    /// block's output lines wrap behind `↪`; its `$ ` and `#` lines stay
    /// whole.
    #[test]
    fn test_code_stays_whole_and_output_wraps() {
        let markdown = "```toml\nsummary = false    # Enable LLM branch summaries (requires [commit.generation])\n# a comment-only line that is long enough to wrap around\n```\n```console\n# Commit everything, staging untracked files too\n$ wt step commit --stage=all --and-a-long-flag\n◎ Generating commit message and committing changes... (2 files, +26)\n```";
        assert_snapshot!(plain(&render_help_markdown(markdown, Some(44))), @"
        summary = false    # Enable LLM branch
                           # summaries (requires
                           # [commit.generation])
        # a comment-only line that is long enough to wrap around
        # Commit everything, staging untracked files too
        wt step commit --stage=all --and-a-long-flag
        ◎ Generating commit message and committing
        ↪ changes... (2 files, +26)
        ");
    }

    /// Prose breaks only at whitespace: not after the hyphen of a hook name,
    /// the slash of a pair, the dot of a host or the dash of a range.
    #[test]
    fn test_prose_breaks_only_at_whitespace() {
        let markdown = "Post-commit hooks run for each PR/MR at worktrunk.dev/schema/list-v2.json over 2,000–2,999 lines";
        for width in 10..40 {
            let rendered = plain(&render_help_markdown(markdown, Some(width)));
            let words: Vec<&str> = rendered.split_whitespace().collect();
            assert_eq!(
                words,
                markdown.split_whitespace().collect::<Vec<_>>(),
                "at {width}"
            );
        }
    }

    /// HTML from the forge prints as its source, blank lines included, its
    /// comments removed wherever they sit: a PR template's prompts inside
    /// `<details>` stay hidden.
    #[test]
    fn test_forge_html_prints_as_written() {
        let template = "<details> <summary>For users: How does this change affect me?</summary>\n  <!--\nDescribe the PR affects users:\n- Which area of Netdata is affected by the change?\n-->\n</details>";
        assert_snapshot!(plain(&render_forge_markdown(template, Some(80))), @"
        <details> <summary>For users: How does this change affect me?</summary>

        </details>
        ");
        assert_snapshot!(plain(&render_forge_markdown("<pre>first\n\nsecond</pre>", Some(80))), @"
        <pre>first

        second</pre>
        ");
        assert_snapshot!(plain(&render_forge_markdown("a\n\n<!-- c -->\n\nb", Some(80))), @"
        a

        b
        ");
    }

    /// A word that fits a column breaks only when that saves lines; a forced
    /// break leaves no tail shorter than three characters; and a code span
    /// that fits its column stays on one line.
    #[test]
    fn test_table_avoids_needless_breaks() {
        let markdown = "| Filter | Example | Description |\n|---|---|---|\n| `codename(n)` | `{{ branch \\| codename(2) }}` | Deterministic friendly words |\n| `hash` | `{{ branch \\| hash }}` | 3-character base36 digest |";
        let rendered = plain(&render_help_markdown(markdown, Some(40)));
        assert!(!rendered.contains("Deterministi\n"), "{rendered}");
        assert_snapshot!(rendered, @"
          Filter      Example    Description   
        ─────────── ─────────── ────────────── 
        codename(n) {{ branch | Deterministic  
                    codename(   friendly words 
                    2) }}                      
        hash        {{ branch | 3-character    
                    hash }}     base36 digest
        ");
    }

    /// A ```json block is highlighted, keys plain like TOML's.
    #[test]
    fn test_json_code_block() {
        assert_snapshot!(help("```json\n{\"ahead\": 3, \"pr\": null}\n```"), @r#"[107m [0m [2m{[0m[2m"ahead"[0m[2m: [0m[2m[33m3[0m[2m, [0m[2m"pr"[0m[2m: [0m[2m[33mnull[0m[2m}[0m"#);
    }
}
