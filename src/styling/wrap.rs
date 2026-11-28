//! Word wrapping for styled text.
//!
//! Text arrives as styled segments ([`StyledString`]): a Markdown parser's
//! inline events, or an ANSI string split by [`spans_from_ansi`]. It leaves as
//! one [`StyledLine`] per output line. Every segment renders with its own style
//! and closes it, so a break never strands a style, and a hyperlink open at a
//! break is closed at the line's end and opened again on the next line.
//!
//! Lines break where Unicode line breaking (UAX #14) allows, as in textwrap:
//! after spaces, between ideographs, after a slash. Two kinds of opportunity
//! are dropped, since breaking there misleads a reader who copies the text: a
//! hyphen breaks only between two letters or digits and never inside a word
//! that starts with one (a command-line flag such as `--no-progressive`), and
//! nothing breaks inside a URL. A tab advances to the next 8-column stop and
//! stays a tab.

use anstyle::Style;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::line::{StyledLine, StyledString};

/// Columns between tab stops, as terminals set them.
const TAB_STOP: usize = 8;

/// What to do with a word wider than its line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LongWords {
    /// Leave it whole, past the width, so a URL or path stays intact.
    Keep,
    /// Break it across lines, after punctuation where that uses at least half
    /// the line, and never leaving a tail of one or two characters. Table cells
    /// take this, since their columns must stay aligned.
    Break,
}

/// The result of a layout: its lines, and how many breaks fell where a reader
/// would rather they didn't.
pub struct Wrapped {
    pub lines: Vec<StyledLine>,
    /// Words broken partway, which only [`LongWords::Break`] does.
    pub broken_words: usize,
    /// Breaks between two words of one styled segment, such as an inline code
    /// span.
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
        for (segment, span) in content.iter().enumerate() {
            atoms.push((
                plain.len(),
                Atom {
                    text: span.text.clone(),
                    style: span.style,
                    segment,
                },
            ));
            if !span.text.starts_with('\x1b') {
                plain.push_str(&span.text);
            }
        }

        // Cut the atoms at each break opportunity into pieces. An escape at an
        // opportunity goes with the text after it.
        let styled: Vec<(usize, usize)> = atoms
            .iter()
            .filter(|(_, atom)| atom.style.is_some() && !atom.is_escape())
            .map(|(start, atom)| (*start, start + atom.text.len()))
            .collect();
        let breaks = break_opportunities(&plain, &styled);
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
        let rest_width = rest.width();
        let mut lines = Vec::new();
        let mut line = first.clone();
        let mut column = first.width();
        let mut has_word = false;
        let mut pending: &[Atom] = &[];
        let mut last_segment: Option<(usize, Option<Style>)> = None;
        let mut broken_words = 0;
        let mut span_breaks = 0;
        // The opener of a hyperlink the text has opened and not yet closed.
        let mut open: Option<String> = None;

        for piece in &self.pieces {
            let space_width = width_of(pending, column);
            let word_width = width_of(&piece.word, column + space_width);
            if has_word && !piece.word.is_empty() && column + space_width + word_width > width {
                let next = piece.word.iter().find(|a| !a.is_escape());
                if let (Some((segment, Some(_))), Some(next)) = (last_segment, next)
                    && next.segment == segment
                {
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
            while long_words == LongWords::Break && column + width_of(&word, column) > width {
                let room = width.saturating_sub(column);
                if room == 0 {
                    if rest_width >= width {
                        break;
                    }
                    next_line(&mut lines, &mut line, rest, &open);
                    column = rest_width;
                    continue;
                }
                let (head, tail) = split_word(&word, room, width.saturating_sub(rest_width));
                for atom in &head {
                    push_atom(&mut line, atom, &mut open);
                }
                broken_words += 1;
                next_line(&mut lines, &mut line, rest, &open);
                column = rest_width;
                word = tail;
            }
            let word_width = width_of(&word, column);
            for atom in &word {
                push_atom(&mut line, atom, &mut open);
            }
            column += word_width;
            has_word = true;
            last_segment = word
                .iter()
                .rev()
                .find(|a| !a.is_escape())
                .map(|a| (a.segment, a.style));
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
/// indent, behind `mark` when given. The indent is capped at half the width.
pub fn wrap_hanging(
    spans: &[StyledString],
    width: usize,
    first: &StyledLine,
    mark: Option<StyledString>,
) -> Vec<StyledLine> {
    let mut rest = first.clone();
    let indent = leading_spaces(spans).min(width.saturating_sub(first.width()) / 2);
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

/// Split an ANSI-styled string into styled segments.
///
/// anstream reads the SGR styles. A hyperlink's OSC 8 opener and closer each
/// become a segment of their own, which takes no columns.
pub fn spans_from_ansi(styled: &str) -> Vec<StyledString> {
    let mut parser = anstream::adapter::WinconBytes::new();
    let mut spans = Vec::new();
    let mut rest = styled;
    loop {
        let (text, link) = match osc8::Hyperlink::parse(rest) {
            Ok(Some((_, range))) => (&rest[..range.start], Some(range)),
            _ => (rest, None),
        };
        for (style, text) in parser.extract_next(text.as_bytes()) {
            spans.push(StyledString {
                text,
                style: (!style.is_plain()).then_some(style),
            });
        }
        let Some(range) = link else {
            break;
        };
        spans.push(StyledString::raw(&rest[range.clone()]));
        rest = &rest[range.end..];
    }
    spans
}

/// The number of spaces `spans` start with.
fn leading_spaces(spans: &[StyledString]) -> usize {
    let mut count = 0;
    for span in spans {
        let text = span.text.trim_start_matches(' ');
        count += span.text.len() - text.len();
        if !text.is_empty() {
            break;
        }
    }
    count
}

/// Byte offsets where `plain` may break, ending with its length.
///
/// Inside a styled segment (`styled` holds their byte ranges), such as an
/// inline code span naming a hook or a path, only whitespace breaks: a break
/// after its hyphen or slash would misquote it.
fn break_opportunities(plain: &str, styled: &[(usize, usize)]) -> Vec<usize> {
    unicode_linebreak::linebreaks(plain)
        .map(|(at, _)| at)
        .filter(|&at| {
            at == plain.len()
                || (allowed_break(plain, at)
                    && (plain[..at].ends_with(char::is_whitespace)
                        || !styled.iter().any(|&(start, end)| start < at && at < end)))
        })
        .collect()
}

/// Whether a UAX #14 opportunity at `at` is one to take: not after a hyphen
/// that doesn't join two letters or digits, nor inside a word that starts
/// with a hyphen or contains a URL.
fn allowed_break(plain: &str, at: usize) -> bool {
    if plain[..at].ends_with(char::is_whitespace) {
        return true;
    }
    let word_start = plain[..at].rfind(char::is_whitespace).map_or(0, |i| {
        i + plain[i..].chars().next().map_or(1, char::len_utf8)
    });
    let word_end = plain[at..]
        .find(char::is_whitespace)
        .map_or(plain.len(), |i| at + i);
    let word = &plain[word_start..word_end];
    if word.contains("://") {
        return false;
    }
    let mut before = plain[..at].chars().rev();
    if before.next() == Some('-') {
        let joins = before.next().is_some_and(char::is_alphanumeric)
            && plain[at..]
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric);
        return joins && !word.starts_with('-');
    }
    true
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

/// The columns `atoms` take starting at `column`, tabs advancing to the next
/// stop.
fn width_of(atoms: &[Atom], column: usize) -> usize {
    let mut at = column;
    for atom in atoms.iter().filter(|a| !a.is_escape()) {
        for grapheme in atom.text.graphemes(true) {
            at += if grapheme == "\t" {
                TAB_STOP - at % TAB_STOP
            } else {
                grapheme.width()
            };
        }
    }
    at - column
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
        line.push(StyledString::raw(osc8::Hyperlink::END.to_string()));
    }
    lines.push(std::mem::replace(line, rest.clone()));
    if let Some(opener) = open {
        line.push(StyledString::raw(opener.clone()));
    }
}

/// Append an atom, merging it into the last segment when they share a style,
/// and track the hyperlink an escape opens or closes.
fn push_atom(line: &mut StyledLine, atom: &Atom, open: &mut Option<String>) {
    if atom.is_escape()
        && let Ok(Some((link, _))) = osc8::Hyperlink::parse(&atom.text)
    {
        *open = (link != osc8::Hyperlink::END).then(|| atom.text.clone());
    }
    match line.segments.last_mut() {
        Some(last)
            if last.style == atom.style && !atom.is_escape() && !last.text.starts_with('\x1b') =>
        {
            last.text.push_str(&atom.text)
        }
        _ => line.push(StyledString {
            text: atom.text.clone(),
            style: atom.style,
        }),
    }
}

/// Split a word to fill `room` columns, the next line holding `line`: after
/// punctuation if a break there keeps at least half the room or leaves a tail
/// that fits the next line, after at least one grapheme, and leaving at least
/// three graphemes for the tail when the word has more than three.
fn split_word(word: &[Atom], room: usize, line: usize) -> (Vec<Atom>, Vec<Atom>) {
    let graphemes: Vec<(usize, &str)> = word
        .iter()
        .enumerate()
        .filter(|(_, a)| !a.is_escape())
        .flat_map(|(i, a)| a.text.graphemes(true).map(move |g| (i, g)))
        .collect();
    let total: usize = graphemes.iter().map(|(_, g)| g.width()).sum();
    let mut taken = 0;
    let mut fit = 0;
    let mut punctuation = None;
    for (count, (_, grapheme)) in graphemes.iter().enumerate() {
        let width = grapheme.width();
        if taken + width > room {
            break;
        }
        taken += width;
        fit = count + 1;
        // After punctuation, if the break keeps half the room, or leaves a
        // tail that fits the next line whole.
        if matches!(*grapheme, "/" | "." | "_" | "-" | "," | ":" | "(")
            && (taken * 2 >= room || total - taken <= line)
        {
            punctuation = Some(fit);
        }
    }
    let mut cut = punctuation.unwrap_or(fit).max(1);
    if graphemes.len() > 3 && graphemes.len() - cut < 3 {
        cut = (graphemes.len() - 3).max(1);
    }

    // Rebuild atoms on each side of the cut.
    let mut head = Vec::new();
    let mut tail = Vec::new();
    let mut seen = 0;
    for atom in word {
        if atom.is_escape() {
            if seen < cut { &mut head } else { &mut tail }.push(atom.clone());
            continue;
        }
        let count = atom.text.graphemes(true).count();
        if seen + count <= cut {
            head.push(atom.clone());
        } else if seen >= cut {
            tail.push(atom.clone());
        } else {
            let split = atom
                .text
                .grapheme_indices(true)
                .nth(cut - seen)
                .map_or(atom.text.len(), |(i, _)| i);
            head.push(Atom {
                text: atom.text[..split].to_string(),
                ..atom.clone()
            });
            tail.push(Atom {
                text: atom.text[split..].to_string(),
                ..atom.clone()
            });
        }
        seen += count;
    }
    (head, tail)
}

#[cfg(test)]
mod tests {
    use anstyle::{AnsiColor, Color};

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

    /// Breaks come from Unicode line breaking: between ideographs, after a
    /// slash and after a hyphen joining two words, but not inside a flag or a
    /// URL.
    #[test]
    fn breaks_where_unicode_allows() {
        let keep = LongWords::Keep;
        let japanese = "日本語の文章を正しく折り返すことができるか確認します。";
        let lines = wrap(japanese, 22, keep);
        assert!(lines.iter().all(|l| l.width() <= 22), "{lines:?}");
        assert_eq!(lines.concat(), japanese);
        assert_eq!(
            wrap("an LLM-generated summary", 12, keep),
            ["an LLM-", "generated", "summary"]
        );
        assert_eq!(
            wrap("use --no-progressive now", 12, keep),
            ["use", "--no-progressive", "now"]
        );
        assert_eq!(
            wrap("see https://worktrunk.dev/config/ now", 20, keep),
            ["see", "https://worktrunk.dev/config/", "now"]
        );
        assert_eq!(
            wrap("per PR/MR status", 6, keep),
            ["per", "PR/MR", "status"]
        );
        // Inside inline code, only whitespace breaks.
        let code = vec![
            StyledString::raw("Prefer "),
            StyledString::styled("post-start", Style::new().dimmed()),
        ];
        let none = StyledLine::new();
        assert_eq!(
            plain(&wrap_spans(&code, 12, &none, &none, keep)),
            ["Prefer", "post-start"]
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

    /// A long word breaks after punctuation when that keeps half the line,
    /// and never leaves a tail of one or two characters.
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
    }

    /// Breaks between two words of a styled segment are counted, so a table
    /// can prefer widths that keep a code span whole.
    #[test]
    fn counts_breaks_inside_a_styled_segment() {
        let dim = Style::new().dimmed();
        let spans = vec![
            StyledString::raw("run "),
            StyledString::styled("wt config state marker", dim),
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
        let template = Prepared::new(&[StyledString::styled("{{ target_worktree_path }}", dim)]);
        assert_eq!(template.widest_word_within(usize::MAX), 26);
    }

    /// A tab advances to the next 8-column stop and stays a tab.
    #[test]
    fn tabs_advance_to_stops() {
        let none = StyledLine::new();
        let lines = wrap_spans(&raw("ab\tcdef ghij"), 12, &none, &none, LongWords::Keep);
        assert_eq!(plain(&lines), ["ab\tcdef", "ghij"]);
    }

    /// A hyperlink open at a break closes at that line's end and reopens on
    /// the next; a trailing closer survives the ANSI split.
    #[test]
    fn hyperlinks_close_at_each_break() {
        let open = "\x1b]8;;https://example.com\x1b\\";
        let close = "\x1b]8;;\x1b\\";
        let input = format!("see {open}the linked words{close}");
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
