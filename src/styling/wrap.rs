//! Word wrapping for styled text.
//!
//! Text arrives as styled segments ([`StyledString`]): a Markdown parser's
//! inline events, a highlighter's tokens, or an ANSI string read by
//! [`spans_from_ansi`]. It leaves as one [`StyledLine`] per output line. Every
//! segment renders with its own style and closes it, so a break never strands
//! a style, and a hyperlink open at a break is closed at the line's end and
//! opened again on the next line.
//!
//! Each segment's [`BreakPolicy`] says where its text may break. Text breaks
//! at whitespace, and between ideographs where Unicode line breaking (UAX #14,
//! via `unicode-linebreak`) allows, so a Japanese sentence wraps. Inline code
//! breaks only at whitespace, and a line of code never. A break never falls
//! inside a word after a hyphen, slash or dot; a word too wide for its line
//! breaks only under [`LongWords::Break`] (table cells), as a forced split. A
//! tab advances to the next 8-column stop and stays a tab.

use ansi_str::AnsiStr;
use anstyle::{Ansi256Color, AnsiColor, Color, Effects, RgbColor, Style};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::line::{BreakPolicy, StyledLine, StyledString};

/// Columns between tab stops, as terminals set them.
const TAB_STOP: usize = 8;
/// The fewest columns that start a broken word at the end of a line.
const MIN_CHUNK: usize = 3;

/// The OSC 8 sequence that closes a hyperlink. [`spans_from_ansi`] writes
/// every hyperlink boundary in this ST-terminated form, so the wrapper can
/// tell an opener from a closer by its text.
const HYPERLINK_CLOSE: &str = "\x1b]8;;\x1b\\";

/// What to do with a word wider than its line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LongWords {
    /// Leave it whole, past the width, so a URL or path stays intact.
    Keep,
    /// Break it across lines: at a space inside it if it has one, else after
    /// punctuation where that keeps half the line or lets the rest fit the
    /// next, never leaving a tail of one or two characters. Table cells take
    /// this, since their columns must stay aligned.
    Break,
}

/// The result of a layout: its lines, and how many breaks fell where a reader
/// would rather they didn't.
pub struct Wrapped {
    pub lines: Vec<StyledLine>,
    /// Words cut by force, which only [`LongWords::Break`] does.
    pub broken_words: usize,
    /// Breaks between two words of one inline code segment.
    pub span_breaks: usize,
}

/// Text with its break opportunities found once, so it can be laid out at
/// many widths.
pub struct Prepared {
    pieces: Vec<Piece>,
}

/// The text between two break opportunities: a word, then the whitespace a
/// break there drops.
#[derive(Default)]
struct Piece {
    word: Vec<Atom>,
    space: Vec<Atom>,
}

/// A run of one segment's text. An escape (a hyperlink boundary) takes no
/// columns.
#[derive(Clone)]
struct Atom {
    text: String,
    style: Option<Style>,
    breaks: BreakPolicy,
    /// The index of the segment it came from.
    segment: usize,
}

impl Atom {
    fn is_escape(&self) -> bool {
        self.text.starts_with('\x1b')
    }
}

impl Prepared {
    pub fn new(content: &[StyledString]) -> Self {
        let mut plain = String::new();
        let mut atoms: Vec<(usize, Atom)> = Vec::new();
        let mut policies: Vec<(usize, usize, BreakPolicy)> = Vec::new();
        for (segment, span) in content.iter().enumerate() {
            let atom = Atom {
                text: span.text.clone(),
                style: span.style,
                breaks: span.breaks,
                segment,
            };
            if !atom.is_escape() {
                policies.push((plain.len(), plain.len() + span.text.len(), span.breaks));
                plain.push_str(&span.text);
            }
            atoms.push((
                plain.len() - if atom.is_escape() { 0 } else { span.text.len() },
                atom,
            ));
        }

        // Cut the atoms at each break opportunity into pieces. An escape at an
        // opportunity goes with the text after it.
        let breaks = break_opportunities(&plain, &policies);
        let mut pieces: Vec<Vec<Atom>> = vec![Vec::new(); breaks.len().max(1)];
        let mut piece = 0;
        for (start, atom) in atoms {
            if atom.is_escape() {
                while piece + 1 < pieces.len() && breaks[piece] <= start {
                    piece += 1;
                }
                pieces[piece].push(atom);
                continue;
            }
            let mut offset = start;
            let mut text = atom.text.as_str();
            while !text.is_empty() {
                while piece + 1 < pieces.len() && breaks[piece] <= offset {
                    piece += 1;
                }
                let end = breaks[piece].saturating_sub(offset).min(text.len());
                let end = if end == 0 { text.len() } else { end };
                pieces[piece].push(Atom {
                    text: text[..end].to_string(),
                    ..atom.clone()
                });
                offset += end;
                text = &text[end..];
            }
        }

        let pieces = pieces.into_iter().map(split_trailing_space).collect();
        Self { pieces }
    }

    /// The width of the widest word no wider than `limit`.
    pub fn widest_word_within(&self, limit: usize) -> usize {
        self.pieces
            .iter()
            .map(|p| width_of(&p.word, 0))
            .filter(|&w| w <= limit)
            .max()
            .unwrap_or(0)
    }

    /// Lay the text out at `width` columns. The first line starts with
    /// `first` and every later line with `rest`; both count toward the
    /// width, so `rest` sets the hanging indent. Whitespace before the first
    /// word stays on the first line; a break drops the whitespace it falls
    /// on, and no line ends in whitespace.
    pub fn layout(
        &self,
        width: usize,
        first: &StyledLine,
        rest: &StyledLine,
        long_words: LongWords,
    ) -> Wrapped {
        let rest_width = prefix_width(rest);
        let mut lines = Vec::new();
        let mut line = first.clone();
        let mut column = prefix_width(first);
        let mut has_word = false;
        let mut pending: &[Atom] = &[];
        let mut last_code_segment: Option<usize> = None;
        let mut broken_words = 0;
        let mut span_breaks = 0;
        // The opener of a hyperlink the text has opened and not yet closed.
        let mut open: Option<String> = None;

        let line_room = width.saturating_sub(rest_width);
        for piece in &self.pieces {
            count_work(1);
            let space_width = width_of(pending, column);
            let word_width = width_of(&piece.word, column + space_width);
            // A word too wide for any line breaks wherever it starts, so it
            // starts on this line when a chunk of it fits there.
            let fills = long_words == LongWords::Break
                && word_width > line_room
                && column + space_width + MIN_CHUNK <= width;
            if has_word
                && !piece.word.is_empty()
                && column + space_width + word_width > width
                && !fills
            {
                let next = piece.word.iter().find(|a| !a.is_escape());
                if next.is_some_and(|n| Some(n.segment) == last_code_segment) {
                    span_breaks += 1;
                }
                next_line(&mut lines, &mut line, rest, &open);
                column = rest_width;
                has_word = false;
            } else if has_word || lines.is_empty() {
                for atom in pending {
                    push_atom(&mut line, atom, &mut open);
                }
                column += space_width;
            }
            pending = &piece.space;
            if piece.word.is_empty() {
                continue;
            }

            let mut word = piece.word.clone();
            if long_words == LongWords::Break
                && line_room > 0
                && column + width_of(&word, column) > width
            {
                if column >= width {
                    next_line(&mut lines, &mut line, rest, &open);
                    column = rest_width;
                }
                let mut chunks = break_word(&word, width - column, line_room);
                word = chunks.pop().unwrap_or_default();
                broken_words += usize::from(!chunks.is_empty());
                for chunk in chunks {
                    for atom in &chunk {
                        push_atom(&mut line, atom, &mut open);
                    }
                    next_line(&mut lines, &mut line, rest, &open);
                    column = rest_width;
                }
            }
            let word_width = width_of(&word, column);
            for atom in &word {
                push_atom(&mut line, atom, &mut open);
            }
            column += word_width;
            has_word = true;
            last_code_segment = word
                .iter()
                .rev()
                .find(|a| !a.is_escape())
                .filter(|a| a.breaks == BreakPolicy::Code)
                .map(|a| a.segment);
        }
        lines.push(line);
        Wrapped {
            lines,
            broken_words,
            span_breaks,
        }
    }
}

/// Wrap `content` to `width` columns; see [`Prepared::layout`].
pub fn wrap_spans(
    content: &[StyledString],
    width: usize,
    first: &StyledLine,
    rest: &StyledLine,
    long_words: LongWords,
) -> Vec<StyledLine> {
    Prepared::new(content)
        .layout(width, first, rest, long_words)
        .lines
}

/// Wrap an ANSI-styled line to `width`, hanging its continuations at its
/// indent, behind `mark` when given. `first` prefixes the first line and counts
/// toward the width, as it does in every continuation. A line that fits comes
/// back unchanged, escapes and all, after `first`.
pub fn wrap_ansi_line(
    styled: &str,
    width: usize,
    first: &StyledLine,
    mark: Option<StyledString>,
) -> Vec<String> {
    let lines = wrap_hanging(&spans_from_ansi(styled), width, first, mark);
    if lines.len() == 1 {
        return vec![first.render() + styled];
    }
    lines.iter().map(StyledLine::render).collect()
}

/// Wrap `spans` to `width` after `first`, continuations hanging at the text's
/// indent (tabs counted to their stops from `first`'s end), behind `mark` when
/// given. The indent is capped at half the width.
pub fn wrap_hanging(
    spans: &[StyledString],
    width: usize,
    first: &StyledLine,
    mark: Option<StyledString>,
) -> Vec<StyledLine> {
    let start = prefix_width(first);
    let text: String = spans.iter().map(|s| s.text.as_str()).collect();
    let leading = &text[..text.len() - text.trim_start_matches([' ', '\t']).len()];
    let mut rest = first.clone();
    let indent = (advance(start, leading) - start).min(width.saturating_sub(start) / 2);
    rest.push_raw(" ".repeat(indent));
    if let Some(mark) = mark {
        rest.push(mark);
    }
    wrap_spans(spans, width, first, &rest, LongWords::Keep)
}

/// Wrap an ANSI-styled line to `width`, continuations hanging at its indent.
/// A line that fits comes back unchanged.
pub fn wrap_styled_text(styled: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![styled.to_string()];
    }
    wrap_ansi_line(styled, width, &StyledLine::new(), None)
}

/// Read an ANSI-styled string into styled segments, in one pass of a VT
/// parser (`anstyle-parse`). Every SGR parameter applies, selective resets
/// included. A hyperlink's OSC 8 opener and closer, BEL- or ST-terminated,
/// each become a segment of their own, written ST-terminated, which takes no
/// columns. Tabs stay; other controls and escapes drop.
pub fn spans_from_ansi(styled: &str) -> Vec<StyledString> {
    let mut reader = AnsiReader::default();
    let mut parser = anstyle_parse::Parser::<anstyle_parse::DefaultCharAccumulator>::new();
    for byte in styled.bytes() {
        parser.advance(&mut reader, byte);
    }
    reader.flush();
    reader.spans
}

#[derive(Default)]
struct AnsiReader {
    spans: Vec<StyledString>,
    style: Style,
    text: String,
}

impl AnsiReader {
    fn flush(&mut self) {
        if !self.text.is_empty() {
            let style = (!self.style.is_plain()).then_some(self.style);
            self.spans
                .push(StyledString::new(std::mem::take(&mut self.text), style));
        }
    }
}

impl anstyle_parse::Perform for AnsiReader {
    fn print(&mut self, c: char) {
        self.text.push(c);
    }

    fn execute(&mut self, byte: u8) {
        if byte == b'\t' {
            self.text.push('\t');
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &anstyle_parse::Params,
        _intermediates: &[u8],
        ignore: bool,
        action: u8,
    ) {
        if action != b'm' || ignore {
            return;
        }
        let style = apply_sgr(self.style, params);
        if style != self.style {
            self.flush();
            self.style = style;
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        if params.first() != Some(&&b"8"[..]) {
            return;
        }
        self.flush();
        let link_params = String::from_utf8_lossy(params.get(1).copied().unwrap_or_default());
        let url =
            String::from_utf8_lossy(&params.get(2..).unwrap_or_default().join(&b';')).into_owned();
        self.spans.push(StyledString::raw(if url.is_empty() {
            HYPERLINK_CLOSE.to_string()
        } else {
            format!("\x1b]8;{link_params};{url}\x1b\\")
        }));
    }
}

/// Apply an SGR sequence's parameters to `style`.
fn apply_sgr(mut style: Style, params: &anstyle_parse::Params) -> Style {
    const UNDERLINES: [Effects; 5] = [
        Effects::UNDERLINE,
        Effects::DOUBLE_UNDERLINE,
        Effects::CURLY_UNDERLINE,
        Effects::DOTTED_UNDERLINE,
        Effects::DASHED_UNDERLINE,
    ];
    let no_underline = UNDERLINES.iter().fold(Effects::new(), |all, &e| all | e);
    let mut params = params.iter();
    while let Some(param) = params.next() {
        let effects = style.get_effects();
        let mut extended = || extended_color(param, &mut params);
        style = match param[0] {
            0 => Style::new(),
            1 => style.effects(effects | Effects::BOLD),
            2 => style.effects(effects | Effects::DIMMED),
            3 => style.effects(effects | Effects::ITALIC),
            4 => match param.get(1).copied().unwrap_or(1) {
                0 => style.effects(effects.remove(no_underline)),
                kind => style.effects(
                    effects.remove(no_underline) | UNDERLINES[usize::from(kind.clamp(1, 5)) - 1],
                ),
            },
            5 | 6 => style.effects(effects | Effects::BLINK),
            7 => style.effects(effects | Effects::INVERT),
            8 => style.effects(effects | Effects::HIDDEN),
            9 => style.effects(effects | Effects::STRIKETHROUGH),
            21 => style.effects(effects.remove(no_underline) | Effects::DOUBLE_UNDERLINE),
            22 => style.effects(effects.remove(Effects::BOLD | Effects::DIMMED)),
            23 => style.effects(effects.remove(Effects::ITALIC)),
            24 => style.effects(effects.remove(no_underline)),
            25 => style.effects(effects.remove(Effects::BLINK)),
            27 => style.effects(effects.remove(Effects::INVERT)),
            28 => style.effects(effects.remove(Effects::HIDDEN)),
            29 => style.effects(effects.remove(Effects::STRIKETHROUGH)),
            code @ 30..=37 => style.fg_color(Some(ansi_color(code - 30, false))),
            38 => style.fg_color(extended()),
            39 => style.fg_color(None),
            code @ 40..=47 => style.bg_color(Some(ansi_color(code - 40, false))),
            48 => style.bg_color(extended()),
            49 => style.bg_color(None),
            58 => style.underline_color(extended()),
            59 => style.underline_color(None),
            code @ 90..=97 => style.fg_color(Some(ansi_color(code - 90, true))),
            code @ 100..=107 => style.bg_color(Some(ansi_color(code - 100, true))),
            _ => style,
        };
    }
    style
}

/// The color of a `38`/`48`/`58` parameter: `5;n` or `2;r;g;b` as parameters
/// after it, or as its own colon-separated subparameters (where `2` may carry
/// a color-space id first).
fn extended_color<'a>(param: &[u16], rest: &mut impl Iterator<Item = &'a [u16]>) -> Option<Color> {
    let values: Vec<u16> = if param.len() > 1 {
        let mut values = param[1..].to_vec();
        if values.first() == Some(&2) && values.len() == 5 {
            values.remove(1);
        }
        values
    } else {
        let kind = rest.next()?.first().copied()?;
        let count = if kind == 5 { 1 } else { 3 };
        std::iter::once(kind)
            .chain(rest.by_ref().take(count).filter_map(|p| p.first().copied()))
            .collect()
    };
    let byte = |i: usize| values.get(i).and_then(|&v| u8::try_from(v).ok());
    match values.first()? {
        5 => Some(Color::Ansi256(Ansi256Color(byte(1)?))),
        2 => Some(Color::Rgb(RgbColor(byte(1)?, byte(2)?, byte(3)?))),
        _ => None,
    }
}

fn ansi_color(index: u16, bright: bool) -> Color {
    use AnsiColor::*;
    let colors = [Black, Red, Green, Yellow, Blue, Magenta, Cyan, White];
    let brights = [
        BrightBlack,
        BrightRed,
        BrightGreen,
        BrightYellow,
        BrightBlue,
        BrightMagenta,
        BrightCyan,
        BrightWhite,
    ];
    let index = usize::from(index.min(7));
    Color::Ansi(if bright {
        brights[index]
    } else {
        colors[index]
    })
}

/// Byte offsets where `plain` may break, ending with its length. `policies`
/// holds each segment's byte range and break policy, in order; an opportunity
/// takes the policy of the segment its preceding character is in.
fn break_opportunities(plain: &str, policies: &[(usize, usize, BreakPolicy)]) -> Vec<usize> {
    let mut segment = 0;
    unicode_linebreak::linebreaks(plain)
        .map(|(at, _)| at)
        .filter(|&at| {
            count_work(1);
            if at == plain.len() {
                return true;
            }
            while segment + 1 < policies.len() && policies[segment].1 < at {
                segment += 1;
            }
            let before = plain[..at].chars().next_back();
            let after = plain[at..].chars().next();
            let space = before.is_some_and(char::is_whitespace);
            let ideographic = [before, after]
                .into_iter()
                .flatten()
                .any(|c| c.width() == Some(2));
            match policies.get(segment).map_or(BreakPolicy::Text, |p| p.2) {
                BreakPolicy::Text | BreakPolicy::Comment => space || ideographic,
                BreakPolicy::Code => space,
                BreakPolicy::Verbatim => false,
            }
        })
        .collect()
}

/// Separate a piece's trailing whitespace from its word.
fn split_trailing_space(atoms: Vec<Atom>) -> Piece {
    let mut piece = Piece::default();
    let mut atoms = atoms;
    while let Some(mut atom) = atoms.pop() {
        if atom.is_escape() {
            piece.space.insert(0, atom);
            continue;
        }
        let trimmed = atom.text.trim_end_matches([' ', '\t']).len();
        if trimmed < atom.text.len() {
            piece.space.insert(
                0,
                Atom {
                    text: atom.text[trimmed..].to_string(),
                    ..atom.clone()
                },
            );
            atom.text.truncate(trimmed);
        }
        if !atom.text.is_empty() {
            atoms.push(atom);
            break;
        }
    }
    // An escape among the trailing whitespace belongs with the word: a
    // hyperlink's closer stays at the end of its text.
    let escapes: Vec<Atom> = piece
        .space
        .iter()
        .filter(|a| a.is_escape())
        .cloned()
        .collect();
    piece.space.retain(|a| !a.is_escape());
    piece.word = atoms;
    piece.word.extend(escapes);
    piece
}

/// The columns a prefix takes from the start of its line, tabs included.
fn prefix_width(prefix: &StyledLine) -> usize {
    prefix
        .segments
        .iter()
        .fold(0, |at, s| advance(at, &s.text.ansi_strip()))
}

/// The column after plain `text` placed at `column`, each tab advancing to
/// the next stop.
pub(super) fn advance(column: usize, text: &str) -> usize {
    text.graphemes(true).fold(column, |at, grapheme| {
        at + if grapheme == "\t" {
            TAB_STOP - at % TAB_STOP
        } else {
            grapheme.width()
        }
    })
}

/// The columns `atoms` take starting at `column`.
fn width_of(atoms: &[Atom], column: usize) -> usize {
    atoms
        .iter()
        .filter(|a| !a.is_escape())
        .fold(column, |at, atom| advance(at, &atom.text))
        - column
}

/// Start a new line, closing a hyperlink open at the old line's end and
/// opening it again after the new line's prefix.
fn next_line(
    lines: &mut Vec<StyledLine>,
    line: &mut StyledLine,
    rest: &StyledLine,
    open: &Option<String>,
) {
    if open.is_some() {
        line.push(StyledString::raw(HYPERLINK_CLOSE));
    }
    lines.push(std::mem::replace(line, rest.clone()));
    if let Some(opener) = open {
        line.push(StyledString::raw(opener.clone()));
    }
}

/// Append an atom, merging it into the last segment when they share a style,
/// and track the hyperlink an escape opens or closes.
fn push_atom(line: &mut StyledLine, atom: &Atom, open: &mut Option<String>) {
    if atom.is_escape() {
        if atom.text == HYPERLINK_CLOSE {
            *open = None;
        } else if atom.text.starts_with("\x1b]8;") {
            *open = Some(atom.text.clone());
        }
    }
    match line.segments.last_mut() {
        Some(last)
            if last.style == atom.style
                && last.breaks == atom.breaks
                && !atom.is_escape()
                && !last.text.starts_with('\x1b') =>
        {
            last.text.push_str(&atom.text)
        }
        _ => line.push(StyledString::new(atom.text.clone(), atom.style).breaking(atom.breaks)),
    }
}

/// One grapheme of a word being split: its atom, its byte range there, its
/// width, and what kind of break may follow it.
struct Grapheme {
    atom: usize,
    start: usize,
    end: usize,
    width: usize,
    space: bool,
    punctuation: bool,
}

/// Split a word that doesn't fit into chunks: the first fills `room`
/// columns, the others `line` columns each, and the last holds what fits.
///
/// A cut is full when it fills half the room or lets the rest fit the next
/// line. It falls at the last full cut at a space inside the word, which
/// neither chunk keeps; else after punctuation, if that is full; else at any
/// space; else at the room's edge. It takes at least one
/// grapheme, and leaves at least three when the word has more than three.
/// One pass over the word.
fn break_word(word: &[Atom], room: usize, line: usize) -> Vec<Vec<Atom>> {
    let mut graphemes = Vec::new();
    for (i, atom) in word.iter().enumerate() {
        if atom.is_escape() {
            graphemes.push(Grapheme {
                atom: i,
                start: 0,
                end: atom.text.len(),
                width: 0,
                space: false,
                punctuation: false,
            });
            continue;
        }
        for (start, g) in atom.text.grapheme_indices(true) {
            count_work(1);
            graphemes.push(Grapheme {
                atom: i,
                start,
                end: start + g.len(),
                width: g.width(),
                space: g.chars().all(char::is_whitespace),
                punctuation: matches!(g, "/" | "." | "_" | "-" | "," | ":" | "("),
            });
        }
    }
    let mut remaining: usize = graphemes.iter().map(|g| g.width).sum();
    // Visible graphemes from each index to the end.
    let mut visible = vec![0; graphemes.len() + 1];
    for i in (0..graphemes.len()).rev() {
        visible[i] = visible[i + 1] + usize::from(graphemes[i].width > 0);
    }

    let mut chunks = Vec::new();
    let mut start = 0;
    let mut room = room;
    while start < graphemes.len() && remaining > room {
        let mut taken = 0;
        let mut end = start;
        let mut space_cut = None;
        let mut full_space_cut = None;
        let mut punctuation_cut = None;
        while end < graphemes.len() && taken + graphemes[end].width <= room {
            count_work(1);
            let g = &graphemes[end];
            // A cut is worth taking when it fills half the room or lets the
            // rest fit the next line.
            let full = |kept: usize| kept * 2 >= room || remaining - kept <= line;
            if g.space && end > start {
                space_cut = Some(end);
                if full(taken) {
                    full_space_cut = Some(end);
                }
            }
            taken += g.width;
            end += 1;
            if g.punctuation && full(taken) {
                punctuation_cut = Some(end);
            }
        }
        let mut cut = full_space_cut
            .or(punctuation_cut)
            .or(space_cut)
            .unwrap_or(end)
            .max(start + 1);
        while cut > start + 1 && visible[cut] < 3 && visible[start] > 3 {
            cut -= 1;
        }
        let head_end = (start..cut)
            .rev()
            .find(|&i| !graphemes[i].space)
            .map_or(cut, |i| i + 1);
        chunks.push(slice_atoms(word, &graphemes[start..head_end]));
        let mut next = cut;
        while next < graphemes.len() && graphemes[next].space {
            next += 1;
        }
        remaining -= graphemes[start..next]
            .iter()
            .map(|g| g.width)
            .sum::<usize>();
        start = next;
        room = line;
    }
    chunks.push(slice_atoms(word, &graphemes[start..]));
    chunks
}

/// The atoms that hold `graphemes`, a contiguous run of one word's.
fn slice_atoms(word: &[Atom], graphemes: &[Grapheme]) -> Vec<Atom> {
    let mut atoms: Vec<Atom> = Vec::new();
    for g in graphemes {
        let source = &word[g.atom];
        match atoms.last_mut() {
            Some(last)
                if last.segment == source.segment && !source.is_escape() && !last.is_escape() =>
            {
                last.text.push_str(&source.text[g.start..g.end]);
            }
            _ => atoms.push(Atom {
                text: source.text[g.start..g.end].to_string(),
                ..source.clone()
            }),
        }
    }
    atoms
}

#[cfg(test)]
thread_local! {
    static WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Count steps of the wrapper's inner loops, so a test can bound how its work
/// grows with the text.
fn count_work(_steps: usize) {
    #[cfg(test)]
    WORK.with(|work| work.set(work.get() + _steps));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[StyledLine]) -> Vec<String> {
        lines.iter().map(StyledLine::plain_text).collect()
    }

    fn raw(text: &str) -> Vec<StyledString> {
        vec![StyledString::raw(text)]
    }

    fn prefix(text: &str) -> StyledLine {
        let mut line = StyledLine::new();
        line.push_raw(text);
        line
    }

    fn wrap(text: &str, width: usize, long_words: LongWords) -> Vec<String> {
        let none = StyledLine::new();
        plain(&wrap_spans(&raw(text), width, &none, &none, long_words))
    }

    /// Breaks fall at spaces, which neither line keeps; a word never breaks.
    #[test]
    fn wraps_at_spaces_and_drops_the_break_space() {
        let keep = LongWords::Keep;
        assert_eq!(wrap("aaaa bbbbb cccc", 10, keep), ["aaaa bbbbb", "cccc"]);
        assert_eq!(wrap("aaaa bbbb cccc", 10, keep), ["aaaa bbbb", "cccc"]);
        assert_eq!(
            wrap("aaaa bbbb  cccc dddd", 10, keep),
            ["aaaa bbbb", "cccc dddd"]
        );
        assert_eq!(wrap("hello    world", 20, keep), ["hello    world"]);
        assert_eq!(wrap("superlongword", 5, keep), ["superlongword"]);
        assert_eq!(
            wrap("  indented text here", 12, keep),
            ["  indented", "text here"]
        );
        assert_eq!(wrap("", 10, keep), [""]);
    }

    /// Text breaks at whitespace and between ideographs, never inside a word
    /// after a hyphen, slash or dot; the policy rides on the segment, so bold
    /// Japanese still wraps and inline code breaks only at spaces.
    #[test]
    fn breaks_where_the_policy_allows() {
        let keep = LongWords::Keep;
        let japanese = "日本語の文章を正しく折り返すことができるか確認します。";
        let lines = wrap(japanese, 22, keep);
        assert!(lines.iter().all(|l| l.width() <= 22), "{lines:?}");
        assert_eq!(lines.concat(), japanese);
        let bold = vec![StyledString::styled(japanese, Style::new().bold())];
        let none = StyledLine::new();
        assert!(wrap_spans(&bold, 22, &none, &none, keep).len() > 1);
        assert_eq!(
            wrap("an LLM-generated summary", 12, keep),
            ["an", "LLM-generated", "summary"]
        );
        assert_eq!(
            wrap("per PR/MR status", 6, keep),
            ["per", "PR/MR", "status"]
        );
        assert_eq!(
            wrap("see worktrunk.dev/schema now", 12, keep),
            ["see", "worktrunk.dev/schema", "now"]
        );
        assert_eq!(
            wrap("use --foo/bar_baz now", 8, keep),
            ["use", "--foo/bar_baz", "now"]
        );
        let code = vec![
            StyledString::raw("run "),
            StyledString::raw("wt config state").breaking(BreakPolicy::Code),
        ];
        assert_eq!(
            plain(&wrap_spans(&code, 10, &none, &none, keep)),
            ["run wt", "config", "state"]
        );
    }

    /// The first and continuation prefixes count toward the width.
    #[test]
    fn prefixes_set_the_hanging_indent() {
        let lines = wrap_spans(
            &raw("primary remote owner path (may include subgroups)"),
            24,
            &prefix("- "),
            &prefix("  "),
            LongWords::Keep,
        );
        assert_eq!(
            plain(&lines),
            [
                "- primary remote owner",
                "  path (may include",
                "  subgroups)"
            ]
        );
    }

    /// A style that spans a break closes at the end of one line and opens
    /// again at the start of the next.
    #[test]
    fn styles_survive_a_break() {
        let green = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Green)));
        let spans = vec![
            StyledString::raw("    "),
            StyledString::styled("\"subject\": \"Add login page\"", green),
        ];
        let rendered: Vec<String> = wrap_spans(
            &spans,
            20,
            &StyledLine::new(),
            &prefix("    "),
            LongWords::Keep,
        )
        .iter()
        .map(StyledLine::render)
        .collect();
        assert_eq!(
            rendered,
            [
                format!("    {green}\"subject\": \"Add{green:#}"),
                format!("    {green}login page\"{green:#}"),
            ]
        );
    }

    /// A word too wide for its line breaks at a space inside it, else after
    /// punctuation, never leaving a tail under three characters, and no
    /// chunk starts with a space.
    #[test]
    fn breaks_long_words() {
        let brk = LongWords::Break;
        assert_eq!(
            wrap("worktree.changes.conflicted", 21, brk),
            ["worktree.changes.", "conflicted"]
        );
        assert_eq!(wrap("abcdefghij", 4, brk), ["abcd", "efg", "hij"]);
        assert_eq!(wrap("destination", 10, brk), ["destinat", "ion"]);
        assert_eq!(wrap("Symbol JSON", 6, brk), ["Symbol", "JSON"]);
        assert_eq!(wrap("not-integrated,", 12, brk), ["not-", "integrated,"]);
        // `.message` may not start a line after its space (UAX #14), so the
        // cut uses the space anyway rather than leaving it at a line start.
        assert_eq!(
            wrap(".short_sha, .message", 14, brk),
            [".short_sha,", ".message"]
        );
        // A word too wide for any line starts on the line it reaches, and a
        // cut at a space that would leave most of the room empty gives way
        // to one after punctuation.
        assert_eq!(
            wrap("run expected_worktree_path_of_branch(branch)", 20, brk),
            ["run expected_", "worktree_path_of_", "branch(branch)"]
        );
        assert_eq!(
            wrap("{{ worktree_path_of_branch(\"main\") }}", 19, brk),
            ["{{ worktree_path_", "of_branch(\"main\")", "}}"]
        );
        // However many cuts a word takes, it counts as one broken word.
        let none = StyledLine::new();
        let cut = Prepared::new(&raw("abcdefghij")).layout(4, &none, &none, brk);
        assert_eq!((cut.lines.len(), cut.broken_words), (3, 1));
    }

    /// A wrapped line neither starts nor ends with a space, wherever the
    /// break falls: between words, in a run of spaces, or in a forced split.
    #[test]
    fn lines_never_start_or_end_with_a_space() {
        let texts = [
            "pre-*: after user hooks.  post-*: alongside them",
            "a  b   c    d",
            "worktree.changes.conflicted  object/null",
            "x ~/.config/worktrunk/config.toml   y",
            "default_branch.ahead, .behind, .diff",
            "{{ upstream }} and {{ base }}",
        ];
        for text in texts {
            for width in 1..40 {
                for long_words in [LongWords::Keep, LongWords::Break] {
                    for line in wrap(text, width, long_words) {
                        assert!(
                            !line.starts_with(' ') && !line.ends_with(' '),
                            "{text:?} at {width}: {line:?}"
                        );
                    }
                }
            }
        }
    }

    /// Breaks between two words of inline code are counted, so a table can
    /// prefer widths that keep a code span whole.
    #[test]
    fn counts_breaks_inside_inline_code() {
        let spans = vec![
            StyledString::raw("run "),
            StyledString::raw("wt config state marker").breaking(BreakPolicy::Code),
        ];
        let none = StyledLine::new();
        let prepared = Prepared::new(&spans);
        assert_eq!(
            prepared
                .layout(16, &none, &none, LongWords::Keep)
                .span_breaks,
            1
        );
        assert_eq!(
            prepared
                .layout(26, &none, &none, LongWords::Keep)
                .span_breaks,
            0
        );
        assert_eq!(prepared.widest_word_within(usize::MAX), 6);
        assert_eq!(prepared.widest_word_within(5), 5);
        // No line may end with `{{` or start with `}}`: a template is one word.
        let template = Prepared::new(&[
            StyledString::raw("{{ target_worktree_path }}").breaking(BreakPolicy::Code)
        ]);
        assert_eq!(template.widest_word_within(usize::MAX), 26);
    }

    /// A tab advances to the next 8-column stop and stays a tab; an indent of
    /// tabs hangs continuations at its display column.
    #[test]
    fn tabs_advance_to_stops() {
        let none = StyledLine::new();
        let lines = wrap_spans(&raw("ab\tcdef ghij"), 12, &none, &none, LongWords::Keep);
        assert_eq!(plain(&lines), ["ab\tcdef", "ghij"]);
        let mark = StyledString::raw("↪ ");
        let hanging = wrap_hanging(&raw("\tone two three four"), 20, &none, Some(mark));
        assert_eq!(plain(&hanging), ["\tone two", "        ↪ three four"]);
    }

    /// A hyperlink open at a break closes at that line's end and reopens on
    /// the next, whichever terminator the input used.
    #[test]
    fn hyperlinks_close_at_each_break() {
        let open = "\x1b]8;;https://example.com\x1b\\";
        let close = "\x1b]8;;\x1b\\";
        for (input_open, input_close) in [
            (open.to_string(), close.to_string()),
            (
                "\x1b]8;;https://example.com\x07".to_string(),
                "\x1b]8;;\x07".to_string(),
            ),
        ] {
            let input = format!("see {input_open}the linked words{input_close}");
            let spans = spans_from_ansi(&input);
            assert_eq!(spans.last().map(|s| s.text.as_str()), Some(close));
            let lines: Vec<String> = wrap_spans(
                &spans,
                12,
                &StyledLine::new(),
                &StyledLine::new(),
                LongWords::Keep,
            )
            .iter()
            .map(StyledLine::render)
            .collect();
            assert_eq!(
                lines,
                [
                    format!("see {open}the{close}"),
                    format!("{open}linked words{close}")
                ]
            );
        }
    }

    /// Selective resets end their own effect only: SGR 24 ends an underline,
    /// 22 ends bold, and the text after is plain.
    #[test]
    fn selective_resets_apply() {
        // Raw SGR: anstyle renders neither selective resets nor colon forms.
        let sgr = |params: &str| format!("\u{1b}[{params}m");
        let spans = spans_from_ansi(&format!(
            "{}link{} plain {}bold red{} red{} tail",
            sgr("4"),
            sgr("24"),
            sgr("1;31"),
            sgr("22"),
            sgr("39")
        ));
        let styles: Vec<(&str, Option<Style>)> =
            spans.iter().map(|s| (s.text.as_str(), s.style)).collect();
        let red = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Red)));
        assert_eq!(
            styles,
            [
                ("link", Some(Style::new().underline())),
                (" plain ", None),
                ("bold red", Some(red.bold())),
                (" red", Some(red)),
                (" tail", None),
            ]
        );
        let colors = spans_from_ansi(&format!(
            "{}a{}b{}c",
            sgr("38;5;208"),
            sgr("38:2::1:2:3"),
            sgr("48;2;4;5;6")
        ));
        assert_eq!(
            colors[0].style,
            Some(Style::new().fg_color(Some(Color::Ansi256(Ansi256Color(208)))))
        );
        assert_eq!(
            colors[1].style,
            Some(Style::new().fg_color(Some(Color::Rgb(RgbColor(1, 2, 3)))))
        );
        assert_eq!(
            colors[2].style.and_then(|s| s.get_bg_color()),
            Some(Color::Rgb(RgbColor(4, 5, 6)))
        );
    }

    /// The wrapper's work grows linearly with the text: a long Japanese
    /// paragraph and a long unbroken table token each take a bounded number of
    /// steps per character.
    #[test]
    fn work_grows_linearly() {
        let measure = |text: &str, long_words: LongWords| {
            WORK.with(|work| work.set(0));
            let none = StyledLine::new();
            wrap_spans(&raw(text), 44, &none, &none, long_words);
            WORK.with(std::cell::Cell::get)
        };
        for n in [1024, 4096] {
            let japanese = "日本語の文章".chars().cycle().take(n).collect::<String>();
            assert!(
                measure(&japanese, LongWords::Keep) <= 4 * n,
                "{n} ideographs"
            );
            let token = "x".repeat(n);
            assert!(
                measure(&token, LongWords::Break) <= 4 * n,
                "{n}-character token"
            );
        }
    }

    /// ANSI input wraps through the same spans; a line that fits is untouched.
    #[test]
    fn wrap_styled_text_reads_ansi() {
        let bold = Style::new().bold();
        let input = format!("  {bold}one two three{bold:#} four");
        assert_eq!(wrap_styled_text(&input, 80), vec![input.clone()]);
        assert_eq!(
            wrap_styled_text(&input, 12),
            [
                format!("  {bold}one two{bold:#}"),
                format!("  {bold}three{bold:#} four")
            ]
        );
    }
}
