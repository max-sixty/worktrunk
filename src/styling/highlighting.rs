//! Syntax highlighting for code shown in the terminal
//!
//! Each highlighter turns source text into one [`StyledLine`] per source line:
//! tree-sitter for bash, synoptic for TOML and JSON. Wrapping, truncating and
//! quoting the lines is the caller's (see `format.rs`).

use anstyle::{AnsiColor, Color, Style};
use synoptic::{TokOpt, from_extension};

use super::format::{LineFit, format_code_with_gutter};
use super::line::{BreakPolicy, StyledLine, StyledString};

/// Highlight a code block in `language`, one styled line per source line.
///
/// Code is [`BreakPolicy::Verbatim`] and comments [`BreakPolicy::Comment`],
/// as the highlighter's own tokens say. `console` is a
/// shell session: lines starting with `$ ` are commands, highlighted as bash
/// with the prompt dropped so a reader can paste them, and a command continues
/// onto the next line after a trailing backslash; a line starting with `#` is
/// a comment among them. Every other line is the commands' output, there to
/// be read: dim [`BreakPolicy::Text`], as is a block with no language or
/// `text`. Other languages with no highlighter are dim and verbatim.
pub fn highlight_code(language: &str, code: &str) -> Vec<StyledLine> {
    match language {
        "toml" => highlight_synoptic(code, "toml"),
        "json" => highlight_synoptic(code, "json"),
        "bash" | "sh" | "shell" => highlight_bash(code),
        "console" => highlight_console(code),
        "" | "text" => code
            .lines()
            .map(|l| dim_line(l, BreakPolicy::Text))
            .collect(),
        _ => code
            .lines()
            .map(|l| dim_line(l, BreakPolicy::Verbatim))
            .collect(),
    }
}

fn dim_line(text: &str, breaks: BreakPolicy) -> StyledLine {
    let mut line = StyledLine::new();
    line.push(StyledString::styled(text, Style::new().dimmed()).breaking(breaks));
    line
}

fn highlight_console(code: &str) -> Vec<StyledLine> {
    let lines: Vec<&str> = code.lines().collect();
    let mut highlighted = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        match lines[i].strip_prefix("$ ") {
            Some(first) => {
                let mut command = vec![first];
                while command.last().is_some_and(|line| line.ends_with('\\')) && i + 1 < lines.len()
                {
                    i += 1;
                    command.push(lines[i]);
                }
                highlighted.extend(highlight_bash(&command.join("\n")));
            }
            None if lines[i].trim_start().starts_with('#') => {
                highlighted.extend(highlight_bash(lines[i]));
            }
            None => highlighted.push(dim_line(lines[i], BreakPolicy::Text)),
        }
        i += 1;
    }
    highlighted
}

// ============================================================================
// Bash Syntax Highlighting
// ============================================================================

/// Maps bash token kinds to anstyle styles
///
/// Token names come from tree-sitter-bash 0.25's highlight queries.
/// Must match the @-names in highlights.scm:
/// - "function": commands (command_name nodes)
/// - "keyword": bash keywords (if, then, for, while, do, done, etc.)
/// - "string": quoted strings
/// - "comment": hash-prefixed comments
/// - "operator": operators (&&, ||, |, $, -, etc.)
/// - "property": variables (variable_name nodes)
/// - "constant": constants/flags
/// - "number": numeric values
/// - "embedded": embedded content
#[cfg(feature = "syntax-highlighting")]
fn bash_token_style(kind: &str) -> Option<Style> {
    // All styles include .dimmed() so highlighted tokens match the dim base text.
    // We do NOT use .bold() because bold (SGR 1) and dim (SGR 2) are mutually
    // exclusive in some terminals like Alacritty - bold would cancel dim.
    match kind {
        // Commands (npm, git, cargo, echo, cd, etc.) - dim blue
        "function" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Blue)))
                .dimmed(),
        ),

        // Keywords (if, then, for, while, do, done, etc.) - dim magenta
        "keyword" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Magenta)))
                .dimmed(),
        ),

        // Strings (quoted values) - dim green
        "string" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Green)))
                .dimmed(),
        ),

        // Operators (&&, ||, |, $, -, >, <, etc.) - dim cyan
        "operator" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Cyan)))
                .dimmed(),
        ),

        // Variables ($VAR, ${VAR}) - tree-sitter-bash 0.25 uses "property" not "variable"
        "property" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Yellow)))
                .dimmed(),
        ),

        // Numbers - dim yellow
        "number" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Yellow)))
                .dimmed(),
        ),

        // Constants/flags (--flag, -f) - dim cyan
        "constant" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Cyan)))
                .dimmed(),
        ),

        // Comments, embedded content, and everything else - no styling (will use base dim)
        _ => None,
    }
}

/// Pick a `(open, close)` placeholder pair whose strings are guaranteed not to
/// appear as substrings of `content`. Starts from the short base `WTO`/`WTC`
/// and suffix-extends with a hex counter until both candidates are absent —
/// the round-trip restore phase replaces these substrings with `{{`/`}}`, so a
/// real collision (e.g., a tempdir name containing `WTC`) would corrupt output.
#[cfg(feature = "syntax-highlighting")]
fn unique_template_placeholders(content: &str) -> (String, String) {
    let mut open = String::from("WTO");
    let mut close = String::from("WTC");
    let mut suffix: u32 = 0;
    while content.contains(&open) || content.contains(&close) {
        suffix = suffix.checked_add(1).expect("placeholder suffix exhausted");
        open = format!("WTO{suffix:X}");
        close = format!("WTC{suffix:X}");
    }
    (open, close)
}

/// Highlight bash, one styled line per source line. Unhighlighted text is dim.
///
/// Uses unified highlighting (the entire command at once), so context carries
/// across line breaks and a multi-line string highlights as one.
#[cfg(feature = "syntax-highlighting")]
pub(super) fn highlight_bash(content: &str) -> Vec<StyledLine> {
    use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

    // Normalize line endings: CRLF to LF, and trim trailing newlines, which
    // would add blank lines. The trim also covers a bare trailing \r: askama
    // strips a template's final newline, so a CRLF checkout leaves renders
    // ending in a lone \r that the pair replacement can't catch.
    let content = content.replace("\r\n", "\n");
    let content = content.trim_end_matches(['\n', '\r']);

    // Replace Jinja template delimiters with identifier placeholders before parsing.
    // Tree-sitter can't parse `{{` and `}}` (especially when split across lines),
    // so we swap them out and restore after highlighting. Placeholders must NOT
    // contain quote characters — they break quote boundaries when adjacent to
    // existing quotes (e.g., `"{{ var }}"` → `""WTO" var "WTC""` with double quotes,
    // or `'text {{ var }}'` → `'text 'WTO'...'WTC''` with single quotes).
    //
    // Close placeholder gets a trailing space so tree-sitter doesn't merge it with
    // adjacent path characters (e.g., `}}/path` → `WTC/path` would be one "function"
    // token, giving the path the wrong color). The space is stripped during restoration.
    //
    // Placeholders must not appear as substrings of `content` — otherwise the
    // restore phase would mangle them into `{{`/`}}`. The base pair `WTO`/`WTC`
    // is 3 alphabetic chars, so any 6-char alphabetic tempdir name has a
    // non-trivial chance of containing one (`OuiWTC` was the case that hit
    // Windows CI). Suffix-extend until we find a collision-free pair.
    let (tpl_open, tpl_close) = unique_template_placeholders(content);
    let normalized = content
        .replace("{{", &tpl_open)
        .replace("}}", &format!("{tpl_close} "));
    let content = normalized.as_str();

    let dim = Style::new().dimmed();
    let string_style = bash_token_style("string").unwrap_or(dim);

    // Tree-sitter bash highlighting. Building the configuration compiles the
    // grammar's query, which costs far more than highlighting a command, so
    // it is built once and shared.
    const HIGHLIGHT_NAMES: [&str; 8] = [
        "function", // Commands like npm, git, cargo
        "keyword",  // Keywords like for, if, while
        "string",   // Quoted strings
        "operator", // Operators like &&, ||, |, $, -
        "comment",  // Comments
        "number",   // Numbers
        "variable", // Variables
        "constant", // Constants/flags
    ];
    static CONFIG: std::sync::OnceLock<HighlightConfiguration> = std::sync::OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        let mut config = HighlightConfiguration::new(
            tree_sitter_bash::LANGUAGE.into(),
            "bash",
            tree_sitter_bash::HIGHLIGHT_QUERY,
            "", // injections query
            "", // locals query
        )
        .expect("tree-sitter-bash HIGHLIGHT_QUERY should be valid");
        config.configure(&HIGHLIGHT_NAMES);
        config
    });
    let highlight_names = HIGHLIGHT_NAMES;

    let mut highlighter = Highlighter::new();
    let highlights = highlighter
        .highlight(
            config,
            content.as_bytes(),
            None, // encoding: None = UTF-8
            None, // cancellation flag
            |_| None,
        )
        .expect("highlighting valid UTF-8 should not fail");

    let mut lines = vec![StyledLine::new()];
    let mut push = |text: &str, style: Style, breaks: BreakPolicy| {
        for (i, part) in text.split('\n').enumerate() {
            if i > 0 {
                lines.push(StyledLine::new());
            }
            if part.is_empty() {
                continue;
            }
            let line = lines.last_mut().expect("lines starts non-empty");
            match line.segments.last_mut() {
                Some(last) if last.style == Some(style) && last.breaks == breaks => {
                    last.text.push_str(part)
                }
                _ => line.push(StyledString::styled(part, style).breaking(breaks)),
            }
        }
    };

    // Template placeholders are restored here, where the active style is known:
    // `{{ }}` renders as a string whether it sits inside one or stands bare.
    let mut pending_highlight: Option<usize> = None;
    let mut active_style: Option<Style> = None;
    let mut ate_tpl_boundary = false;
    let mut breaks = BreakPolicy::Verbatim;

    for event in highlights {
        match event.expect("bash highlighting does not fail") {
            HighlightEvent::Source { start, end } => {
                let Some(text) = content.get(start..end) else {
                    continue;
                };
                // Strip boundary space inserted after TPL_CLOSE for token separation.
                // The space may land in a separate Source event from TPL_CLOSE itself.
                let mut text = if std::mem::take(&mut ate_tpl_boundary) {
                    text.strip_prefix(' ').unwrap_or(text)
                } else {
                    text
                };

                // Apply pending highlight style. Skip for pure placeholder tokens —
                // tree-sitter sees e.g. `WTC` as a "function" but that's meaningless;
                // placeholder restoration handles the styling.
                let is_placeholder = text == tpl_close || text == tpl_open;
                if let Some(idx) = pending_highlight.take()
                    && let Some(name) = highlight_names.get(idx)
                {
                    breaks = if *name == "comment" {
                        BreakPolicy::Comment
                    } else {
                        BreakPolicy::Verbatim
                    };
                    if let Some(style) = bash_token_style(name)
                        && !is_placeholder
                    {
                        active_style = Some(style);
                    }
                }
                let base = active_style.unwrap_or(dim);

                while !text.is_empty() {
                    let open = text.find(&tpl_open).map(|at| (at, true));
                    let close = text.find(&tpl_close).map(|at| (at, false));
                    let Some((at, is_open)) = [open, close].into_iter().flatten().min() else {
                        push(text, base, breaks);
                        break;
                    };
                    push(&text[..at], base, breaks);
                    if is_open {
                        push("{{", string_style, breaks);
                        text = &text[at + tpl_open.len()..];
                    } else {
                        push("}}", string_style, breaks);
                        text = &text[at + tpl_close.len()..];
                        match text.strip_prefix(' ') {
                            Some(rest) => text = rest,
                            None => ate_tpl_boundary = text.is_empty(),
                        }
                    }
                }
            }
            HighlightEvent::HighlightStart(idx) => {
                pending_highlight = Some(idx.0);
            }
            HighlightEvent::HighlightEnd => {
                pending_highlight = None;
                active_style = None;
                breaks = BreakPolicy::Verbatim;
            }
        }
    }
    lines
}

/// Without tree-sitter, bash shows as plain text.
#[cfg(not(feature = "syntax-highlighting"))]
pub(super) fn highlight_bash(content: &str) -> Vec<StyledLine> {
    content
        .lines()
        .map(|line| {
            let mut styled = StyledLine::new();
            styled.push(StyledString::raw(line).breaking(BreakPolicy::Verbatim));
            styled
        })
        .collect()
}

// ============================================================================
// TOML and JSON Syntax Highlighting
// ============================================================================

/// Formats TOML content with syntax highlighting using synoptic
///
/// Lines show whole, however wide: this shows a reader's real config file.
/// Returns formatted output without trailing newline (consistent with
/// format_with_gutter and format_bash_with_gutter).
pub fn format_toml(content: &str) -> String {
    format_code_with_gutter(highlight_synoptic(content, "toml"), None, LineFit::Keep)
}

/// Highlight with synoptic's highlighter for the file `extension`. Unstyled
/// text (keys, punctuation, whitespace) is dim. In JSON, a string whose next
/// non-whitespace character is `:`, on its line or a later one, is a key and
/// stays dim like a TOML key.
fn highlight_synoptic(content: &str, extension: &str) -> Vec<StyledLine> {
    // Synoptic expands each tab in the tokens it returns to `tab_width`
    // spaces. At a width of 1 its tokens match the source character for
    // character, so their text is taken from the source, tabs kept.
    let mut highlighter =
        from_extension(extension, 1).unwrap_or_else(|| panic!("synoptic supports {extension}"));
    let dim = Style::new().dimmed();
    let lines: Vec<String> = content.lines().map(|s| s.to_string()).collect();
    highlighter.run(&lines);

    let tokens: Vec<Vec<(String, Option<String>)>> = lines
        .iter()
        .enumerate()
        .map(|(y, line)| {
            let mut source = line.chars();
            highlighter
                .line(y, line)
                .into_iter()
                .map(|token| {
                    let (text, kind) = match token {
                        TokOpt::Some(text, kind) => (text, Some(kind)),
                        TokOpt::None(text) => (text, None),
                    };
                    let text = source.by_ref().take(text.chars().count()).collect();
                    (text, kind)
                })
                .collect()
        })
        .collect();

    // Synoptic reads a `#` inside a string as a comment. TOML's own lexer
    // says where each comment starts; a comment runs to the end of its line.
    let comment_starts: Vec<usize> = match extension {
        "toml" => toml_parser::Source::new(content)
            .lex()
            .filter(|token| token.kind() == toml_parser::lexer::TokenKind::Comment)
            .map(|token| token.span().start())
            .collect(),
        _ => Vec::new(),
    };
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(content.match_indices('\n').map(|(at, _)| at + 1))
        .collect();
    // Where line `y`'s comment starts, as a byte offset in `content`.
    let comment_on = |y: usize| {
        comment_starts.iter().copied().find(|&start| {
            start >= line_starts[y] && line_starts.get(y + 1).is_none_or(|&next| start < next)
        })
    };

    let followed_by_colon = |y: usize, i: usize| {
        tokens[y][i + 1..]
            .iter()
            .chain(tokens[y + 1..].iter().flatten())
            .map(|(text, _)| text.trim_start())
            .find(|text| !text.is_empty())
            .is_some_and(|text| text.starts_with(':'))
    };

    tokens
        .iter()
        .enumerate()
        .map(|(y, line)| {
            let mut styled = StyledLine::new();
            let mut at = line_starts[y];
            let comment = comment_on(y);
            for (i, (text, kind)) in line.iter().enumerate() {
                let key = extension == "json"
                    && kind.as_deref() == Some("string")
                    && followed_by_colon(y, i);
                let style = kind.as_deref().filter(|_| !key).and_then(token_style);
                let style = style.unwrap_or(dim);
                // A token can run past where the comment starts (synoptic
                // reads a string's `#` as one); it splits there.
                let split = comment.map_or(text.len(), |c| c.saturating_sub(at).min(text.len()));
                let (code, rest) = text.split_at(split);
                for (part, breaks) in [(code, BreakPolicy::Verbatim), (rest, BreakPolicy::Comment)]
                {
                    if !part.is_empty() {
                        styled.push(StyledString::styled(part, style).breaking(breaks));
                    }
                }
                at += text.len();
            }
            styled
        })
        .collect()
}

/// Maps synoptic's TOML and JSON token kinds to anstyle styles
///
/// Token names come from synoptic's TOML and JSON highlighters:
/// - "string": quoted strings
/// - "comment": hash-prefixed comments (TOML)
/// - "boolean": true/false values
/// - "table": table headers [...] (TOML)
/// - "digit": numeric values
/// - "keyword": `null` (JSON), `inf` and `nan` (TOML)
fn token_style(kind: &str) -> Option<Style> {
    // All styles include .dimmed() so highlighted tokens match the dim base text,
    // consistent with bash_token_style(). We do NOT use .bold() because bold (SGR 1)
    // and dim (SGR 2) are mutually exclusive in some terminals like Alacritty.
    match kind {
        // Strings (quoted values) - dim green
        "string" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Green)))
                .dimmed(),
        ),

        // Comments (hash-prefixed) - dim (no color, just subdued)
        "comment" => Some(Style::new().dimmed()),

        // Table headers [table] and [[array]] - dim cyan
        "table" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Cyan)))
                .dimmed(),
        ),

        // Booleans, numbers and null - dim yellow
        "boolean" | "digit" | "keyword" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Yellow)))
                .dimmed(),
        ),

        // Everything else (operators, punctuation, keys) - no styling (will use base dim)
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;

    use super::*;

    fn render(lines: &[StyledLine]) -> String {
        lines
            .iter()
            .map(StyledLine::render)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Each bash token type maps to the expected color.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_bash_token_styles() {
        let cases = [
            ("function", AnsiColor::Blue),
            ("keyword", AnsiColor::Magenta),
            ("string", AnsiColor::Green),
            ("operator", AnsiColor::Cyan),
            ("constant", AnsiColor::Cyan),
            ("property", AnsiColor::Yellow),
            ("number", AnsiColor::Yellow),
        ];
        for (name, expected_color) in cases {
            let style =
                bash_token_style(name).unwrap_or_else(|| panic!("{name} should have a style"));
            assert_eq!(
                style.get_fg_color(),
                Some(Color::Ansi(expected_color)),
                "{name} should be {expected_color:?}"
            );
        }
        // Unknown/unstyled tokens return None
        assert!(bash_token_style("unknown").is_none());
        assert!(bash_token_style("comment").is_none());
        assert!(bash_token_style("embedded").is_none());
    }

    /// Each TOML and JSON token type maps to the expected color.
    #[test]
    fn test_token_styles() {
        let cases = [
            ("string", AnsiColor::Green),
            ("table", AnsiColor::Cyan),
            ("boolean", AnsiColor::Yellow),
            ("digit", AnsiColor::Yellow),
            ("keyword", AnsiColor::Yellow),
        ];
        for (name, expected_color) in cases {
            let style = token_style(name).unwrap_or_else(|| panic!("{name} should have a style"));
            assert_eq!(
                style.get_fg_color(),
                Some(Color::Ansi(expected_color)),
                "{name} should be {expected_color:?}"
            );
        }
        // Comments have a style but no specific color (dimmed)
        assert!(token_style("comment").is_some());
        // Unknown tokens return None
        assert!(token_style("unknown").is_none());
        assert!(token_style("key").is_none());
        assert!(token_style("operator").is_none());
    }

    /// format_toml produces highlighted, guttered output for various inputs.
    #[test]
    fn test_format_toml() {
        assert_snapshot!(format_toml("[section]\nkey = \"value\""), @r#"
        [107m [0m [2m[36m[section][0m
        [107m [0m [2mkey = [0m[2m[32m"value"[0m
        "#);
        assert_snapshot!(
            format_toml("[table]\nkey1 = \"value1\"\nkey2 = 42\n# comment\nkey3 = false"),
            @r#"
        [107m [0m [2m[36m[table][0m
        [107m [0m [2mkey1 = [0m[2m[32m"value1"[0m
        [107m [0m [2mkey2 = [0m[2m[33m42[0m
        [107m [0m [2m# comment[0m
        [107m [0m [2mkey3 = [0m[2m[33mfalse[0m
        "#
        );
        assert_snapshot!(format_toml(""), @"");
    }

    /// A config file shows whole lines, however wide, so a reader's own file
    /// keeps its line breaks.
    #[test]
    fn test_format_toml_keeps_long_lines() {
        let line = format!("command = \"{}\"", "x ".repeat(100));
        assert_eq!(format_toml(&line).lines().count(), 1);
    }

    /// JSON keys stay dim like TOML keys; values, numbers, booleans and null
    /// take the TOML palette.
    #[test]
    fn test_json_keys_are_plain() {
        assert_snapshot!(
            render(&highlight_code("json", r#"{"branch": "feature", "ahead": 3, "main": false, "pr": null}"#)),
            @r#"[2m{[0m[2m"branch"[0m[2m: [0m[2m[32m"feature"[0m[2m, [0m[2m"ahead"[0m[2m: [0m[2m[33m3[0m[2m, [0m[2m"main"[0m[2m: [0m[2m[33mfalse[0m[2m, [0m[2m"pr"[0m[2m: [0m[2m[33mnull[0m[2m}[0m"#
        );
    }

    /// A key stays dim when its colon is on the next line.
    #[test]
    fn test_json_key_with_colon_on_the_next_line() {
        let lines = highlight_code("json", "{\"key\"\n  : \"value\"}");
        let key = lines[0]
            .segments
            .iter()
            .find(|s| s.text == "\"key\"")
            .unwrap();
        assert_eq!(key.style, Some(Style::new().dimmed()));
        let value = lines[1]
            .segments
            .iter()
            .find(|s| s.text == "\"value\"")
            .unwrap();
        assert_eq!(value.style, token_style("string"));
    }

    /// A `#` inside a TOML string isn't a comment, so the editor recipe for
    /// manual commit messages stays whole in `wt config show`; a real
    /// trailing comment still wraps at its column.
    #[test]
    fn test_toml_hash_in_a_string_is_not_a_comment() {
        let fit = |toml: &str, width: usize| -> Vec<String> {
            crate::styling::fit_code_lines(highlight_synoptic(toml, "toml"), width, LineFit::Keep)
                .iter()
                .map(StyledLine::plain_text)
                .collect()
        };
        let recipe = r#"command = '''f=$(mktemp); printf '\n\n' > "$f"; sed 's/^/# /' >> "$f"; ${EDITOR:-vi} "$f" < /dev/tty > /dev/tty; grep -v '^#' "$f"'''"#;
        assert_eq!(fit(recipe, 100), [recipe]);
        let multiline =
            "command = '''\nsed 's/^/# /' some long text that runs well past the width\n'''";
        assert_eq!(fit(multiline, 30), multiline.lines().collect::<Vec<_>>());
        assert_eq!(
            fit("x = 1    # one two three four", 22),
            ["x = 1    # one two", "         # three four"]
        );
        // A comment after a string holding `#` wraps like any other.
        assert_eq!(
            fit(
                "ticket = \"echo '#123'\"   # look up the ticket by number",
                40
            ),
            [
                "ticket = \"echo '#123'\"   # look up the",
                "                         # ticket by",
                "                         # number"
            ]
        );
    }

    /// TOML keeps its tabs, which synoptic would expand.
    #[test]
    fn test_toml_keeps_tabs() {
        let lines = highlight_code("toml", "key\t= \"a\tb\"");
        assert_eq!(lines[0].plain_text(), "key\t= \"a\tb\"");
    }

    /// In a console block, only `$ ` lines are commands: the prompt goes and
    /// the command is highlighted, continuing past a trailing backslash.
    /// Output lines are dim and unhighlighted.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_console_highlights_only_commands() {
        let code = "$ wt merge \\\n    --yes\n◎ Scaling branch in 0.02s\n✓ Merged";
        assert_snapshot!(render(&highlight_code("console", code)), @r"
        [2m[34mwt[0m[2m merge \[0m
        [2m    [0m[2m[36m--yes[0m
        [2m◎ Scaling branch in 0.02s[0m
        [2m✓ Merged[0m
        ");
    }

    /// Regression: tree-sitter identifies `&&` as operators even at line ends.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_unified_multiline_highlighting() {
        use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

        let cmd = "echo 'line1' &&\necho 'line2' &&\necho 'line3'";

        let highlight_names = vec![
            "function", "keyword", "string", "operator", "comment", "number", "variable",
            "constant",
        ];

        let mut config = HighlightConfiguration::new(
            tree_sitter_bash::LANGUAGE.into(),
            "bash",
            tree_sitter_bash::HIGHLIGHT_QUERY,
            "",
            "",
        )
        .unwrap();
        config.configure(&highlight_names);

        let mut highlighter = Highlighter::new();

        let mut output = String::new();
        let highlights = highlighter
            .highlight(&config, cmd.as_bytes(), None, None, |_| None)
            .unwrap();
        for event in highlights {
            match event.unwrap() {
                HighlightEvent::Source { start, end } => {
                    output.push_str(&cmd[start..end]);
                }
                HighlightEvent::HighlightStart(idx) => {
                    output.push_str(&format!("[{}:", highlight_names[idx.0]));
                }
                HighlightEvent::HighlightEnd => {
                    output.push(']');
                }
            }
        }

        assert_snapshot!(output, @"
        [function:echo] [string:'line1'] [operator:&&]
        [function:echo] [string:'line2'] [operator:&&]
        [function:echo] [string:'line3']
        ");
    }

    /// Regression: `{{ }}` inside double quotes are restored without breaking highlighting.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_template_vars_inside_quotes_restored() {
        let cmd = r#"if [ "{{ target }}" = "main" ]; then git pull && git push; fi"#;
        let plain: Vec<String> = highlight_bash(cmd)
            .iter()
            .map(StyledLine::plain_text)
            .collect();
        assert_eq!(plain, [cmd]);
    }

    /// Regression: template syntax `{{ }}` doesn't prevent command identification.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_highlighting_with_template_syntax() {
        use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

        let cmd = "echo {{ branch }} && mkdir {{ path }}";

        let highlight_names = vec!["function", "keyword", "string", "operator", "constant"];

        let mut config = HighlightConfiguration::new(
            tree_sitter_bash::LANGUAGE.into(),
            "bash",
            tree_sitter_bash::HIGHLIGHT_QUERY,
            "",
            "",
        )
        .unwrap();
        config.configure(&highlight_names);

        let mut highlighter = Highlighter::new();

        let mut output = String::new();
        let highlights = highlighter
            .highlight(&config, cmd.as_bytes(), None, None, |_| None)
            .unwrap();
        for event in highlights {
            match event.unwrap() {
                HighlightEvent::Source { start, end } => {
                    output.push_str(&cmd[start..end]);
                }
                HighlightEvent::HighlightStart(idx) => {
                    output.push_str(&format!("[{}:", highlight_names[idx.0]));
                }
                HighlightEvent::HighlightEnd => {
                    output.push(']');
                }
            }
        }

        assert_snapshot!(output, @"[function:echo] {{ branch }} [operator:&&] [function:mkdir] {{ path }}");
    }

    /// Regression: content containing the base `WTC`/`WTO` placeholder substrings
    /// (e.g., a Windows tempdir name whose 6 random alphabetic chars happen to
    /// include `WTC`) round-trips through the highlighter unchanged. Without the
    /// `unique_template_placeholders` guard, the restore phase would replace the
    /// `WTC` inside the path with `}}` and corrupt the output.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_content_containing_placeholder_substring_is_preserved() {
        for content in [r"D:\tmp\.tmpOuiWTC\repo/../repo.feature", "echo /a/b/WTO/c"] {
            let plain: Vec<String> = highlight_bash(content)
                .iter()
                .map(StyledLine::plain_text)
                .collect();
            assert_eq!(plain, [content]);
        }
    }

    /// A bare trailing \r is normalized away rather than parsed as content.
    ///
    /// Askama strips a template's final newline; on a CRLF checkout (Windows
    /// builds without eol control) that leaves the render ending in a lone \r,
    /// which tree-sitter would otherwise emit as a trailing token.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_trailing_cr_is_normalized() {
        assert_eq!(
            render(&highlight_bash("echo hello\r")),
            render(&highlight_bash("echo hello")),
        );
        assert_eq!(
            render(&highlight_bash("function wt\n    wt $argv\nend\r")),
            render(&highlight_bash("function wt\n    wt $argv\nend")),
        );
    }
}
