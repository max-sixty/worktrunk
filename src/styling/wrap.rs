//! Word wrapping and truncation for styled text.
//!
//! Text arrives as styled segments ([`StyledString`]): a Markdown parser's
//! inline events, a highlighter's tokens, or an ANSI string split by
//! `ansi-str`. It leaves as one [`StyledLine`] per output line. Every segment
//! renders with its own style and closes it, so a break never strands a style
//! and no line has to re-open what the one before it left open.

use anstyle::{AnsiColor, Color, Effects, RgbColor, Style};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::line::{StyledLine, StyledString};
use super::visual_width;

/// What to do with a word wider than its line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LongWords {
    /// Leave it whole, past the width, so a URL or path stays intact.
    Keep,
    /// Break it across lines, after punctuation where that uses at least half
    /// the line. Table cells take this, since their columns must stay aligned.
    Break,
}

/// Wrap `content` at spaces to `width` columns.
///
/// The first line starts with `first` and every later line with `rest`. Both
/// count toward the width, so `rest` sets the hanging indent. Spaces before
/// the first word stay on the first line. A break drops the spaces it falls
/// on, and no line ends in spaces. Runs of spaces between words on one line
/// are kept, which keeps code aligned. Adjacent segments with the same style
/// merge.
pub fn wrap_spans(
    content: &[StyledString],
    width: usize,
    first: &StyledLine,
    rest: &StyledLine,
    long_words: LongWords,
) -> Vec<StyledLine> {
    let rest_width = rest.width();
    let mut lines = Vec::new();
    let mut line = first.clone();
    let mut line_width = first.width();
    let mut has_word = false;
    let mut spaces: Vec<StyledString> = Vec::new();
    let mut spaces_width = 0;

    for token in tokenize(content) {
        if token.space {
            if has_word || lines.is_empty() {
                spaces_width += token.width;
                spaces.extend(token.segments);
            }
            continue;
        }
        if has_word && line_width + spaces_width + token.width > width {
            lines.push(std::mem::replace(&mut line, rest.clone()));
            line_width = rest_width;
            spaces.clear();
            spaces_width = 0;
        }
        for segment in spaces.drain(..) {
            push_merged(&mut line, segment);
        }
        line_width += spaces_width;
        spaces_width = 0;

        let mut word = token.segments;
        let mut word_width = token.width;
        while long_words == LongWords::Break && line_width + word_width > width {
            let room = width.saturating_sub(line_width);
            if room == 0 {
                lines.push(std::mem::replace(&mut line, rest.clone()));
                line_width = rest_width;
                if rest_width >= width {
                    break;
                }
                continue;
            }
            let (head, tail) = split_word(&word, room);
            for segment in head {
                push_merged(&mut line, segment);
            }
            lines.push(std::mem::replace(&mut line, rest.clone()));
            line_width = rest_width;
            word_width = tail.iter().map(StyledString::width).sum();
            word = tail;
        }
        for segment in word {
            push_merged(&mut line, segment);
        }
        line_width += word_width;
        has_word = true;
    }
    lines.push(line);
    lines
}

/// The width of the widest word in `content`: the narrowest column it fits
/// without a word breaking.
pub fn widest_word(content: &[StyledString]) -> usize {
    tokenize(content)
        .into_iter()
        .filter(|token| !token.space)
        .map(|token| token.width)
        .max()
        .unwrap_or(0)
}

/// Wrap an ANSI-styled line at spaces to `width`, hanging continuations at the
/// line's indent. A line that fits comes back unchanged, escapes and all.
pub fn wrap_styled_text(styled: &str, width: usize) -> Vec<String> {
    if width == 0 || visual_width(styled) <= width {
        return vec![styled.to_string()];
    }
    let spans = spans_from_ansi(styled);
    let mut rest = StyledLine::new();
    rest.push_raw(" ".repeat(leading_spaces(&spans).min(width / 2)));
    wrap_spans(&spans, width, &StyledLine::new(), &rest, LongWords::Keep)
        .iter()
        .map(StyledLine::render)
        .collect()
}

/// Truncate `line` to `width` columns, its last column an `ellipsis`. The
/// ellipsis takes that column even after spaces, so the chopped rows of a
/// table end in a column of ellipses at the edge.
pub fn chop_line(line: StyledLine, width: usize, ellipsis: StyledString) -> StyledLine {
    if line.width() <= width {
        return line;
    }
    let (head, _) = split_at_width(&line.segments, width.saturating_sub(ellipsis.width()));
    let mut chopped = StyledLine { segments: head };
    chopped.push(ellipsis);
    chopped
}

/// Replace tabs with spaces up to the next multiple of `tab_width` columns,
/// so that a wrapped or gutter-quoted line keeps the indent a tab gave it.
pub fn expand_tabs(line: StyledLine, tab_width: usize) -> StyledLine {
    if !line.segments.iter().any(|s| s.text.contains('\t')) {
        return line;
    }
    let mut column = 0;
    let segments = line
        .segments
        .into_iter()
        .map(|segment| {
            let mut text = String::with_capacity(segment.text.len());
            for grapheme in segment.text.graphemes(true) {
                if grapheme == "\t" {
                    let pad = tab_width - column % tab_width;
                    text.push_str(&" ".repeat(pad));
                    column += pad;
                } else {
                    text.push_str(grapheme);
                    column += grapheme.width();
                }
            }
            StyledString { text, ..segment }
        })
        .collect();
    StyledLine { segments }
}

/// The number of spaces `spans` start with.
pub fn leading_spaces(spans: &[StyledString]) -> usize {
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

/// Split an ANSI-styled string into styled segments.
///
/// `ansi-str` tracks the SGR state; an escape it doesn't interpret, such as an
/// OSC 8 hyperlink, stays in the text of the segment that follows it.
pub fn spans_from_ansi(styled: &str) -> Vec<StyledString> {
    ansi_str::get_blocks(styled)
        .map(|block| StyledString {
            text: block.text().to_string(),
            style: anstyle_from(block.style()),
        })
        .collect()
}

fn anstyle_from(style: &ansi_str::Style) -> Option<Style> {
    let effects = [
        (style.is_bold(), Effects::BOLD),
        (style.is_faint(), Effects::DIMMED),
        (style.is_italic(), Effects::ITALIC),
        (style.is_underline(), Effects::UNDERLINE),
        (
            style.is_slow_blink() || style.is_rapid_blink(),
            Effects::BLINK,
        ),
        (style.is_inverse(), Effects::INVERT),
        (style.is_hide(), Effects::HIDDEN),
        (style.is_crossedout(), Effects::STRIKETHROUGH),
    ]
    .into_iter()
    .filter(|(on, _)| *on)
    .fold(Effects::new(), |all, (_, effect)| all | effect);
    let style = Style::new()
        .fg_color(style.foreground().map(color_from))
        .bg_color(style.background().map(color_from))
        .effects(effects);
    (!style.is_plain()).then_some(style)
}

fn color_from(color: ansi_str::Color) -> Color {
    use ansi_str::Color as C;
    let ansi = match color {
        C::Black => AnsiColor::Black,
        C::Red => AnsiColor::Red,
        C::Green => AnsiColor::Green,
        C::Yellow => AnsiColor::Yellow,
        C::Blue => AnsiColor::Blue,
        C::Magenta | C::Purple => AnsiColor::Magenta,
        C::Cyan => AnsiColor::Cyan,
        C::White => AnsiColor::White,
        C::BrightBlack => AnsiColor::BrightBlack,
        C::BrightRed => AnsiColor::BrightRed,
        C::BrightGreen => AnsiColor::BrightGreen,
        C::BrightYellow => AnsiColor::BrightYellow,
        C::BrightBlue => AnsiColor::BrightBlue,
        C::BrightMagenta | C::BrightPurple => AnsiColor::BrightMagenta,
        C::BrightCyan => AnsiColor::BrightCyan,
        C::BrightWhite => AnsiColor::BrightWhite,
        C::Fixed(n) => return Color::Ansi256(n.into()),
        C::Rgb(r, g, b) => return Color::Rgb(RgbColor(r, g, b)),
    };
    Color::Ansi(ansi)
}

/// A run of spaces or of non-spaces, which may cross segments.
struct Token {
    space: bool,
    segments: Vec<StyledString>,
    width: usize,
}

fn tokenize(content: &[StyledString]) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    for segment in content {
        let mut text = segment.text.as_str();
        while let Some(c) = text.chars().next() {
            let space = c == ' ';
            let end = text
                .find(|c: char| (c == ' ') != space)
                .unwrap_or(text.len());
            let piece = StyledString {
                text: text[..end].to_string(),
                style: segment.style,
            };
            let width = piece.width();
            match tokens.last_mut() {
                Some(token) if token.space == space => {
                    token.width += width;
                    token.segments.push(piece);
                }
                _ => tokens.push(Token {
                    space,
                    segments: vec![piece],
                    width,
                }),
            }
            text = &text[end..];
        }
    }
    tokens
}

fn push_merged(line: &mut StyledLine, segment: StyledString) {
    match line.segments.last_mut() {
        Some(last) if last.style == segment.style => last.text.push_str(&segment.text),
        _ => line.segments.push(segment),
    }
}

/// Split a word to fill `room` columns, after punctuation if a break there
/// keeps at least half the room, and after at least one grapheme.
fn split_word(word: &[StyledString], room: usize) -> (Vec<StyledString>, Vec<StyledString>) {
    let mut taken = 0;
    let mut punctuation = None;
    for segment in word {
        for grapheme in segment.text.graphemes(true) {
            let width = grapheme.width();
            if taken + width > room {
                break;
            }
            taken += width;
            if matches!(grapheme, "/" | "." | "_" | "-" | "," | ":" | "(") && taken * 2 >= room {
                punctuation = Some(taken);
            }
        }
    }
    split_at_width(word, punctuation.unwrap_or(room).max(1))
}

/// Split segments at `width` columns, keeping a grapheme whole: one that would
/// straddle the cut goes to the tail. The head takes at least one grapheme.
fn split_at_width(
    segments: &[StyledString],
    width: usize,
) -> (Vec<StyledString>, Vec<StyledString>) {
    let mut head = Vec::new();
    let mut taken = 0;
    for (i, segment) in segments.iter().enumerate() {
        let mut cut = None;
        for (offset, grapheme) in segment.text.grapheme_indices(true) {
            let w = grapheme.width();
            if taken + w > width && !(head.is_empty() && taken == 0 && offset == 0) {
                cut = Some(offset);
                break;
            }
            taken += w;
        }
        match cut {
            None => head.push(segment.clone()),
            Some(offset) => {
                if offset > 0 {
                    head.push(StyledString {
                        text: segment.text[..offset].to_string(),
                        style: segment.style,
                    });
                }
                let mut tail = vec![StyledString {
                    text: segment.text[offset..].to_string(),
                    style: segment.style,
                }];
                tail.extend(segments[i + 1..].iter().cloned());
                return (head, tail);
            }
        }
    }
    (head, Vec::new())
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

    /// Breaks fall at spaces, which neither line keeps; a word never breaks.
    #[test]
    fn wraps_at_spaces_and_drops_the_break_space() {
        let none = StyledLine::new();
        let wrap = |text: &str, width| {
            plain(&wrap_spans(
                &raw(text),
                width,
                &none,
                &none,
                LongWords::Keep,
            ))
        };
        assert_eq!(wrap("aaaa bbbbb cccc", 10), ["aaaa bbbbb", "cccc"]);
        assert_eq!(wrap("aaaa bbbb cccc", 10), ["aaaa bbbb", "cccc"]);
        assert_eq!(wrap("aaaa bbbb  cccc dddd", 10), ["aaaa bbbb", "cccc dddd"]);
        assert_eq!(wrap("hello    world", 20), ["hello    world"]);
        assert_eq!(wrap("superlongword", 5), ["superlongword"]);
        assert_eq!(
            wrap("  indented text here", 12),
            ["  indented", "text here"]
        );
        assert_eq!(wrap("", 10), [""]);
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

    /// A long word breaks after punctuation when that keeps half the line.
    #[test]
    fn breaks_long_words_after_punctuation() {
        let none = StyledLine::new();
        let wrap = |text: &str, width| {
            plain(&wrap_spans(
                &raw(text),
                width,
                &none,
                &none,
                LongWords::Break,
            ))
        };
        assert_eq!(
            wrap("worktree.changes.conflicted", 21),
            ["worktree.changes.", "conflicted"]
        );
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("a-bcdefghij", 6), ["a-bcde", "fghij"]);
        assert_eq!(wrap("Symbol JSON", 6), ["Symbol", "JSON"]);
    }

    /// The widest word sets a column's minimum.
    #[test]
    fn widest_word_crosses_segments() {
        let spans = vec![
            StyledString::raw("see wt"),
            StyledString::styled("config", Style::new().dimmed()),
            StyledString::raw(" now"),
        ];
        assert_eq!(widest_word(&spans), 8);
    }

    /// A chopped line's last column is the ellipsis, wherever the cut falls.
    #[test]
    fn chop_ends_at_the_edge() {
        let line = prefix("hello world and more");
        assert_eq!(
            chop_line(line.clone(), 7, StyledString::raw("…")).plain_text(),
            "hello …"
        );
        assert_eq!(
            chop_line(line.clone(), 8, StyledString::raw("…")).plain_text(),
            "hello w…"
        );
        assert_eq!(
            chop_line(line, 30, StyledString::raw("…")).plain_text(),
            "hello world and more"
        );
    }

    /// Tabs expand at display columns.
    #[test]
    fn tabs_expand_to_tab_stops() {
        assert_eq!(expand_tabs(prefix("\tab\tc"), 4).plain_text(), "    ab  c");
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
