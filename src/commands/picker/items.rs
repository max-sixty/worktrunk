//! Skim item implementations.
//!
//! The unified [`PickerRow`] (a branch/worktree row or a listed `--prs` row,
//! distinguished by [`PickerRowSubject`]) and the header row, both implementing
//! `SkimItem` for the interactive selector.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ansi_to_tui::IntoText;
use anstyle::Reset;
use color_print::{cformat, cstr};
use dashmap::DashMap;
use ratatui::style::{Color, Modifier};
use ratatui::text::{Line, Span};
use skim::prelude::*;
use worktrunk::git::{Repository, select_comparison_base};
use worktrunk::styling::{HINT_SYMBOL, INFO_SYMBOL, WARNING_SYMBOL, visual_width};

use super::super::list::ci_status::{PrRef, PrStatus, ReviewState};
use super::super::list::model::ListItem;
use super::log_formatter::{
    FIELD_DELIM, batch_fetch_stats, format_log_output, process_log_with_dimming, strip_hash_markers,
};
use super::pager::{diff_pager, pipe_through_pager};
use super::pr_pane;
use super::preview::{PreviewMode, PreviewStateData};
use super::preview_cache;
use super::preview_notify::PreviewNotifier;
use super::preview_orchestrator::{PreviewDemand, SpawnGeneration};

/// Parse a pre-rendered ANSI string into a single ratatui `Line` for skim's
/// item list. skim's `DisplayContext::to_line` only applies match-highlight
/// styling to plain text, so the picker — whose rows already carry SGR color
/// codes — converts them itself. Rows are single lines; spans from any parsed
/// lines are flattened into one. A parse failure falls back to the raw text.
///
/// Resets in the source ANSI (`\x1b[0m`, `\x1b[39m`) parse to unset colors
/// rather than the terminal default, so a span after one takes skim's
/// line-level row style — the selected row's `current:237` foreground rather
/// than a light-on-light default on dark themes. Backgrounds are cleared too:
/// the rows are foreground-only, and a span background would leave holes in the
/// selected row's gray highlight (`current_bg`).
pub(super) fn ansi_to_line(s: &str) -> Line<'static> {
    ansi_to_line_with(s, PreviewStateData::is_colorless())
}

fn ansi_to_line_with(s: &str, colorless: bool) -> Line<'static> {
    match s.into_text() {
        Ok(text) => Line::from(
            text.lines
                .into_iter()
                .flat_map(|line| line.spans)
                .map(|mut span| {
                    span.style.bg = None;
                    if colorless {
                        span.style.fg = None;
                        span.style.underline_color = None;
                    }
                    span
                })
                .collect::<Vec<Span<'static>>>(),
        ),
        Err(_) => Line::from(s.to_string()),
    }
}

/// Strip ANSI SGR color parameters from `s`, preserving non-color attributes
/// (bold, dim, italic, underline, reverse video, and resets) and non-SGR CSI
/// sequences.
fn strip_sgr_colors(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(esc) = rest.find("\x1b[") {
        out.push_str(&rest[..esc]);
        let after_csi = &rest[esc + 2..];
        let Some((end, final_ch)) = after_csi
            .char_indices()
            .find(|&(_, c)| !c.is_ascii_digit() && c != ';' && c != ':')
        else {
            out.push_str(&rest[esc..]);
            return out;
        };
        let params = &after_csi[..end];
        rest = &after_csi[end + final_ch.len_utf8()..];
        if final_ch != 'm' || params.is_empty() {
            out.push_str("\x1b[");
            out.push_str(params);
            out.push(final_ch);
            continue;
        }
        let mut kept = Vec::new();
        let mut codes = params.split(';');
        while let Some(part) = codes.next() {
            let head = part.split(':').next().unwrap_or(part);
            match head.parse::<u16>().unwrap_or(0) {
                // Extended colors: colon form (`38:2::r:g:b`, `38:5:n`) is one
                // `;`-separated token; semicolon form consumes its arguments.
                38 | 48 | 58 => {
                    if !part.contains(':') {
                        match codes.next() {
                            Some("5") => {
                                let _ = codes.next();
                            }
                            Some("2") => {
                                for _ in 0..3 {
                                    let _ = codes.next();
                                }
                            }
                            _ => {}
                        }
                    }
                }
                30..=49 | 59 | 90..=107 => {}
                _ => kept.push(part),
            }
        }
        if !kept.is_empty() {
            out.push_str("\x1b[");
            out.push_str(&kept.join(";"));
            out.push('m');
        }
    }
    out.push_str(rest);
    out
}

/// Foreground for faint text on the *selected* row.
///
/// A removable worktree (integrated / same commit as the default branch) renders
/// its branch and path gray — the "safe to delete" signal — via the `DIM`
/// modifier (foreground unset; see `list::render`). That works everywhere except
/// under the picker's cursor: skim paints the current row with
/// `current:237,current_bg:251` as a *line-level* style, so a `DIM` span inherits
/// foreground 237 and the faint attribute washes out against the light selection
/// background — the gray vanishes exactly when the row is highlighted. A
/// span-level foreground overrides the line-level `current`, so re-anchoring the
/// faint text to an explicit muted gray makes the de-emphasis read through the
/// selection. Gray 240 (`#585858`) gives about 4.2:1 contrast on the 251 bar
/// (`#c6c6c6`) while still reading lighter than the row's 237 text; the earlier
/// 245 matched the off-cursor faint gray but fell to about 2:1, which was hard to
/// read on dark themes, where the bright bar stands out (#1264). See
/// [`anchor_faint_under_selection`].
const SELECTED_FAINT_FG: Color = Color::Indexed(240);

/// Re-anchor a row's faint (`DIM`) spans to an explicit gray when it is the
/// selected row, so the de-emphasis survives skim's selection highlight.
///
/// Scoped to the current row only — `wt list` and unselected picker rows keep
/// their `DIM` styling untouched. skim tells the row its selection state through
/// `DisplayContext::base_style`: the `current` style (a concrete foreground) on
/// the cursor row, `normal` (foreground `Reset`) on every other. A concrete
/// foreground is therefore the "this row is selected" discriminator. Only faint
/// spans with no explicit foreground are touched (an already-colored span, e.g.
/// a green diff count, overrides `current` on its own and must keep its color);
/// the `DIM` modifier is dropped so the gray renders solid rather than dimming a
/// second time into the light background.
///
/// The discriminator relies on the picker's color scheme leaving `normal`'s
/// foreground unset (`fg:-1` in the `.color(...)` string in `picker::mod`, which
/// parses to `Reset`). Giving `fg` a concrete index there would make *every*
/// row's `base_style.fg` concrete and so read as selected — keep `fg:-1`.
fn anchor_faint_under_selection(
    mut line: Line<'static>,
    context: &DisplayContext,
) -> Line<'static> {
    let is_selected = !matches!(context.base_style.fg, None | Some(Color::Reset));
    if is_selected {
        for span in &mut line.spans {
            if span.style.add_modifier.contains(Modifier::DIM)
                && matches!(span.style.fg, None | Some(Color::Reset))
            {
                span.style.fg = Some(SELECTED_FAINT_FG);
                span.style.add_modifier.remove(Modifier::DIM);
            }
        }
    }
    line
}

/// Canonical identity of a picker row.
///
/// Local rows wrap the Git model's [`worktrunk::git::GitItemId`], so
/// worktrees are path-keyed and branch-only rows are full-ref-keyed. Listed
/// PR/MR rows use their structured forge reference. Display labels and skim's
/// string `output()` tokens are intentionally not identities.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum PickerRowId {
    Local(worktrunk::git::GitItemId),
    ChangeRequest(PrRef),
}

impl PickerRowId {
    pub(super) fn local(item: &ListItem) -> Self {
        Self::Local(item.id().clone())
    }

    pub(super) fn change_request(pr_ref: PrRef) -> Self {
        Self::ChangeRequest(pr_ref)
    }
}

impl std::fmt::Display for PickerRowId {
    /// Tagged diagnostic form; never parsed back into an identity.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local(key) => key.fmt(f),
            Self::ChangeRequest(pr_ref) => {
                write!(f, "{}{}", pr_ref.ref_type().syntax(), pr_ref.number)
            }
        }
    }
}

/// Cache key for pre-computed previews: `(canonical row identity, mode, text
/// width)`. Build one with [`preview_cache_key`], which decides whether the
/// width belongs in it.
pub(super) type PreviewCacheKey = (PickerRowId, PreviewMode, Option<usize>);

/// The cache key for `row`'s `mode` pane at text width `width`.
///
/// A pane laid out to the width and recomputable on demand keys on it, so a
/// terminal resize misses and re-renders at the new width instead of showing
/// the startup layout. Two kinds of content key with `None` instead: a Summary,
/// stored raw and wrapped at display time, and the forge-fetched panes (any
/// row's Comments, a `--prs` row's Log), fetched once per session, which keep
/// their startup wrapping rather than fall back to a loading placeholder with
/// nothing to refill it.
pub(super) fn preview_cache_key(
    row: PickerRowId,
    mode: PreviewMode,
    width: usize,
) -> PreviewCacheKey {
    let width = match (&row, mode) {
        (_, PreviewMode::Summary | PreviewMode::Comments)
        | (PickerRowId::ChangeRequest(_), PreviewMode::Log) => None,
        _ => Some(width),
    };
    (row, mode, width)
}

/// Drop `row`'s `mode` entries at every width — the invalidation for a pane
/// whose inputs changed, whatever width it was last rendered at.
pub(super) fn evict_preview(cache: &PreviewCache, row: &PickerRowId, mode: PreviewMode) {
    cache.retain(|(r, m, _), _| !(r == row && *m == mode));
}

/// Cache for pre-computed previews, keyed by [`PreviewCacheKey`].
/// Shared across all PickerRows for background pre-computation. This is the
/// in-memory tier and the only one `preview()` reads; the disk tiers and the
/// invalidation rules are mapped in [`super::preview_orchestrator`].
pub(super) type PreviewCache = Arc<DashMap<PreviewCacheKey, String>>;

/// Per-row live `pr_status` for the `pr` tab, shared with the collect handler.
/// Primed from the CI cache at skeleton time, then overwritten as the live
/// `CiStatus` task reports (`progressive_handler::PickerHandler::on_update`).
/// `None` = the fetch hasn't reported yet (Loading); `Some(None)` = no PR;
/// `Some(Some(status))` = a PR/MR with status.
pub(super) type PrStatusSlot = Arc<Mutex<Option<Option<PrStatus>>>>;

/// Per-row live content signals for the local-checkout tabs, shared with the
/// collect handler. Like [`PrStatusSlot`], the frozen `item` snapshot can't
/// carry these (its `counts` / `upstream` / `working_tree_status` are `None` at
/// skeleton and never update), so the handler mirrors them here as the list
/// pipeline lands (`on_update`). Read live by [`PickerRow::render_preview`]
/// to dim a tab once its diff is known empty.
pub(super) type LocalContentSlot = Arc<Mutex<LocalContent>>;

/// Prefix on a worktree-backed item's `output()` token. Detached worktrees
/// all share the `(detached)` branch label, so `output()` returns the
/// worktree path (which is unique) behind this prefix instead.
pub(super) const WORKTREE_OUTPUT_PREFIX: &str = "worktree-path:";

/// Per-row data the picker needs at key-press time, looked up by the row's
/// `output()` token: the `alt-y` (copy branch) / `alt-o` (open PR/MR URL)
/// shortcuts, and the `alt-x` in-place branch morph (see [`MorphHandle`]).
///
/// The callbacks read the *selected* `Arc<dyn SkimItem>` straight off skim's
/// `App`, but skim's cross-thread `downcast_ref` is unreliable (see
/// `picker_item_identifier`), so the row's typed fields and shared slots aren't
/// reachable that way. This table carries them instead, keyed by the same
/// `output()` token both sides already share. It's filled where the rows are
/// built — `progressive_handler::on_skeleton` for worktree/branch rows,
/// `prs::stream_open_prs` for `--prs` rows — and read by the keybinding
/// callbacks in `picker::install_shortcut_keybindings` and the `alt-x` removal
/// in `picker::AltXRemover`.
pub(super) struct RowShortcutData {
    /// The row's branch name — what `alt-y` copies. `None` for a detached
    /// worktree (no branch), which makes `alt-y` a no-op rather than copying
    /// the `"(detached)"` label. For a `--prs` row this is the PR/MR's head
    /// branch.
    pub branch: Option<String>,
    /// Where `alt-o` finds the row's PR/MR URL.
    pub url: RowUrl,
    /// Handles for the `alt-x` in-place branch morph, when this row is a
    /// linked worktree whose branch could outlive it. `None` for `--prs` rows
    /// and the primary worktree (nothing to morph into). See [`MorphHandle`].
    pub morph: Option<MorphHandle>,
}

/// Shared handles that let `alt-x` morph a worktree row into a `/ branch` row
/// in place — no reload, no cursor move — when a removal keeps the (unmerged)
/// branch. The `alt-x` remover rewrites the row's display through these slots and
/// flips [`morphed`](Self::morphed); the same `Arc`s back the live
/// [`PickerRow`], so skim repaints the one row on the next `Event::Render`.
///
/// Reached by the remover through the shared [`RowShortcutData`] table (the
/// `downcast_ref` route is unreliable cross-thread), so every field is an `Arc`
/// the handler already built for the row in `on_skeleton`.
pub(super) struct MorphHandle {
    /// Worktree snapshot — the source the remover clones (flipping `kind` to
    /// `Branch`) to render the `/ branch` line on the live layout.
    pub item: Arc<ListItem>,
    /// skim's display source for this row. The morph swaps the worktree line
    /// for the rendered branch line here; the revert (failed removal) swaps it
    /// back.
    pub rendered: Arc<Mutex<String>>,
    /// Dimmed to `working_tree: Some(false)` on morph so the `working_tree`
    /// preview tab — there's no worktree left to diff — reads as empty.
    pub local_content: LocalContentSlot,
    /// Shared with [`PickerRow::output`]: once set, the row's selection
    /// token is the bare branch name (a branch-only row) instead of the
    /// worktree path.
    pub morphed: Arc<AtomicBool>,
}

/// Source of a row's PR/MR URL for the `alt-o` shortcut.
pub(super) enum RowUrl {
    /// Worktree/branch row: the URL (if any) lives in the live `pr_status`
    /// slot, populated only once the CI fetch reports — so `alt-o` is a no-op
    /// until the row's PR resolves.
    Live(PrStatusSlot),
    /// `--prs` row: the URL is known when the row is built.
    Static(Option<String>),
}

impl RowUrl {
    /// The row's URL, if one is known right now.
    pub(super) fn resolve(&self) -> Option<String> {
        match self {
            RowUrl::Live(slot) => match &*slot.lock().unwrap() {
                Some(Some(status)) => status.url.clone(),
                _ => None,
            },
            RowUrl::Static(url) => url.clone(),
        }
    }
}

/// The `alt-y` / `alt-o` lookup table, keyed by `output()` token. Shared between
/// the collect handler and `--prs` thread (which fill it) and the keybinding
/// callbacks (which read it). Rebuilt on every skeleton, so a refresh re-collect
/// repopulates it.
pub(super) type ShortcutTable = Arc<Mutex<std::collections::HashMap<String, RowShortcutData>>>;

/// The collect [`LayoutConfig`](crate::commands::list::layout::LayoutConfig),
/// handed from the collect thread to the picker so `alt-x` can render a
/// `/ branch` row on the same grid as the worktree rows (the in-place morph).
/// `LayoutConfig` is `!Sync`, so it rides behind a lock; `None` until the first
/// skeleton lands, overwritten on each refresh. Shared (like [`ShortcutTable`])
/// between the per-spawn handler that fills it and the `alt-x` remover that
/// reads it.
pub(super) type LayoutSlot = Arc<Mutex<Option<crate::commands::list::layout::LayoutConfig>>>;

/// The `output()` token for a worktree/branch row: the unique worktree path
/// (behind [`WORKTREE_OUTPUT_PREFIX`]) for any worktree-backed row, else the
/// bare branch name. Shared by [`PickerRow::output`] and the shortcut
/// table fill in `progressive_handler::on_skeleton`, so the selection token and
/// the lookup key can't drift.
pub(super) fn worktree_output_token(item: &ListItem, branch_name: &str) -> String {
    match item.worktree_path() {
        Some(path) => format!("{WORKTREE_OUTPUT_PREFIX}{}", path.to_string_lossy()),
        None => branch_name.to_string(),
    }
}

/// A `--prs` picker's header shows a dim "loading…" line while the forge call
/// is still in flight, since its rows arrive (~1s) after the local rows. The
/// `--prs` thread clears `pending` and repaints once the fetch resolves (rows
/// sent, no PRs, or error). Absent (`None`) on non-`--prs` pickers, where every
/// row is present at skeleton.
pub(super) struct HeaderLoading {
    pub pending: Arc<AtomicBool>,
    /// Pre-rendered dim "loading…" line (ANSI). Shown *in place of* the column
    /// labels, not appended — a full-width header would clip the suffix.
    pub marker_ansi: String,
}

/// A transient header line shown in place of the column labels for a beat, then
/// cleared — the in-picker echo of an `alt-x` that declined to remove a row (the
/// current worktree, or an unmerged branch-only row). The same reason still
/// drains to stderr on exit (the stash stays the fallback); this just lands it
/// immediately, in the header where the user is looking, so the *why* isn't
/// missed when the row visibly stays put.
///
/// Shared picker-lifetime between the header item (which renders it) and
/// [`AltXRemover`](super::AltXRemover) (which sets it and schedules the clear).
/// `generation` bumps on every `set`, and a clear only fires when its captured
/// generation still matches — so a newer flash can't be wiped early by an older
/// flash's timer.
#[derive(Default)]
pub(super) struct HeaderFlash {
    message: Mutex<Option<String>>,
    generation: AtomicU64,
}

impl HeaderFlash {
    /// Show `message` (pre-rendered ANSI) and return this set's generation, to
    /// be handed to the clear timer.
    pub fn set(&self, message: String) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        *self.message.lock().unwrap() = Some(message);
        generation
    }

    /// Clear the flash, but only if no newer `set` happened since `generation`.
    ///
    /// The generation is read *under* the message lock so the check and the clear
    /// are atomic against a concurrent `set` (which bumps the generation before it
    /// takes this same lock): an interleaved `set` either bumps the generation
    /// before this load (so the check fails and the new flash survives) or installs
    /// its message strictly after this clear releases the lock (so it wins). A read
    /// outside the lock could pass the check, then have a newer `set` slip in before
    /// the clear, wiping a brand-new flash.
    pub fn clear_if_current(&self, generation: u64) {
        let mut message = self.message.lock().unwrap();
        if self.generation.load(Ordering::Relaxed) == generation {
            *message = None;
        }
    }

    /// The flash line currently showing, if any.
    pub fn current(&self) -> Option<String> {
        self.message.lock().unwrap().clone()
    }
}

/// Header item for column names (non-selectable)
pub(super) struct HeaderSkimItem {
    pub display_text: String,
    pub display_text_with_ansi: String,
    pub loading: Option<HeaderLoading>,
    /// Transient "couldn't remove this row" message; shown in place of the
    /// labels for a beat after a declined `alt-x` (see [`HeaderFlash`]).
    pub flash: Arc<HeaderFlash>,
}

impl SkimItem for HeaderSkimItem {
    fn text(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.display_text)
    }

    fn display(&self, _context: DisplayContext) -> Line<'_> {
        // A declined-removal flash takes the slot first: it's the most recent
        // user action and self-clears after a beat. `ansi_to_line` returns an
        // owned `Line<'static>`, so rendering from the cloned local is fine.
        if let Some(flash) = self.flash.current() {
            return ansi_to_line(&flash);
        }
        // While the --prs fetch is in flight, show the loading line in place of
        // the column labels — appending would clip off the right edge of a
        // full-width header. The labels return when the rows land.
        if let Some(loading) = &self.loading
            && loading.pending.load(Ordering::Relaxed)
        {
            return ansi_to_line(&loading.marker_ansi);
        }
        ansi_to_line(&self.display_text_with_ansi)
    }

    fn output(&self) -> Cow<'_, str> {
        Cow::Borrowed("") // Headers produce no output if selected
    }
}

/// What the shared porcelain snapshot says about the worktree diff path.
/// Only an untracked file requires the temporary-index path; tracked-only
/// changes can diff against the real index without copying or updating one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorktreeDiffState {
    Clean,
    TrackedOnly,
    HasUntracked,
    /// Status is an optimization hint, not the authority for rendering. If it
    /// fails, use the inclusive path and let the actual diff report success or
    /// failure rather than incorrectly declaring the tree clean.
    Unknown,
}

/// Append the PR/MR fields a row filters on — reference (`#123`/`!7`), title,
/// author — to `text`, space-separated, in the order shared by worktree rows
/// and listed `--prs` rows. A PR thus filters identically however it's shown,
/// the rule the picker holds to. Empty title/author are skipped; the caller
/// owns the trailing gutter glyph (which must stay last). `text` is assumed
/// non-empty (it starts with the branch), so every token is space-prefixed.
pub(super) fn push_pr_search_tokens(
    text: &mut String,
    reference: PrRef,
    title: Option<&str>,
    author: Option<&str>,
) {
    for token in [
        Some(reference.to_string()),
        title
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned),
        author
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    {
        text.push(' ');
        text.push_str(&token);
    }
}

/// Wrapper to implement SkimItem for ListItem.
///
/// Progressive updates live inside `rendered` — the picker handler rewrites
/// the ANSI-colored display string in place as task results arrive. skim
/// renders on demand, so the handler pokes an `Event::Render` after each
/// mutation (see `progressive_handler`); skim then re-reads `display()` and the
/// new value surfaces — no re-send through the item channel.
///
/// The matcher text (`text()`) is assembled live from `search_base` + the
/// `gutter` glyph + the current `pr_status` slot, so a PR's reference, title,
/// and author become filterable the moment the CI fetch lands them — the same
/// fields a listed `--prs` row filters on (see [`push_pr_search_tokens`]). skim
/// re-reads `text()` on each query keystroke, so the live PR data folds in
/// without a re-send; the row may re-rank as that data streams in during the
/// first frame.
pub(super) struct PickerRow {
    /// The stable, skeleton-time head of the matcher text: the Branch column's
    /// text — branch name, or the abbreviated HEAD for a detached worktree —
    /// plus, for a worktree row, the distinct worktree path. The PR tokens and
    /// trailing gutter glyph are appended live in `text()`.
    pub search_base: String,
    /// Trailing gutter glyph (`@`/`^`/`+`/`/`/`|`, or `#` for a listed `--prs`
    /// row), kept last in `text()` so a typed sigil filters by row kind. A
    /// skeleton-time fact from `ItemKind::gutter_glyph`.
    pub gutter: char,
    /// Current ANSI-colored display line. For a worktree row it starts as the
    /// skeleton render and is replaced in place as data arrives; for a `--prs`
    /// row it's built once and never mutated.
    pub rendered: Arc<Mutex<String>>,
    /// The row's identity-bearing data. Keeping local checkout data and listed
    /// change-request identity in one enum makes the row key a derivation of
    /// the subject rather than parallel state that constructors can mismatch.
    pub subject: PickerRowSubject,
    /// Branch name (the head branch for a `--prs` row). Used by switch
    /// selection and the `pr` pane's branch line; never as identity.
    pub branch_name: String,
    /// Selection result returned by `output()`, and the `shortcut_table` key.
    /// `worktree_output_token` (`worktree-path:<path>` or `<branch>`) for a
    /// worktree row; `pr:N` / `mr:N` for a `--prs` row. This is a user-facing
    /// address token, distinct from the typed preview key.
    pub output_token: String,
    /// Shared cache for pre-computed previews (all modes)
    pub preview_cache: PreviewCache,
    /// PR/MR status for the `pr`/`comments` tabs and matcher tokens. Live for a
    /// local row, pre-filled and static for a listed `--prs` row.
    pub pr_status: PrStatusSlot,
    /// Surfaces a background preview fill without a keystroke. `preview()`
    /// records the row's awaited `(preview_key, mode)` here on every render; the
    /// orchestrator pokes a repaint when that key's compute lands (see
    /// [`PreviewNotifier`]).
    pub notifier: Arc<PreviewNotifier>,
}

/// Identity-bearing data for one picker row.
///
/// Local rows derive their canonical key from the contained [`ListItem`];
/// listed PR/MR rows derive it from their structured forge reference. This is
/// also the single axis the preview and output paths branch on.
pub(super) enum PickerRowSubject {
    Local(LocalCheckout),
    ChangeRequest(PrRef),
}

impl PickerRowSubject {
    fn id(&self) -> PickerRowId {
        match self {
            Self::Local(local) => PickerRowId::local(&local.item),
            Self::ChangeRequest(pr_ref) => PickerRowId::change_request(*pr_ref),
        }
    }

    fn local(&self) -> Option<&LocalCheckout> {
        match self {
            Self::Local(local) => Some(local),
            Self::ChangeRequest(_) => None,
        }
    }
}

/// The local-git-backed half of a [`PickerRow`]: present for local worktree and
/// branch-only rows. A listed `--prs` row is a
/// [`PickerRowSubject::ChangeRequest`] instead and renders its local
/// diff/summary tabs as placeholders.
pub(super) struct LocalCheckout {
    /// The row's snapshot `ListItem`, for the demand worker: a `preview()`
    /// cache miss on a local-git tab sends this item to [`PreviewDemand`] so
    /// the awaited tab is computed immediately instead of waiting for the
    /// precompute queue. The same frozen skeleton-time snapshot the
    /// orchestrator's precompute captures.
    pub item: Arc<ListItem>,
    /// The orchestrator's demand channel (see [`PreviewDemand`]), shared by
    /// every local row like the notifier.
    pub demand: Arc<PreviewDemand>,
    /// The spawn this row belongs to. Carried into every demand request so
    /// the channel can refuse a row an `alt-r` rebuild superseded — a
    /// pre-refresh row repainting during the reload window would otherwise
    /// re-seed the just-cleared cache from its frozen `item` (see the
    /// orchestrator's *Spawn generations* docs).
    pub spawn_gen: SpawnGeneration,
    /// Whether this branch has an upstream tracking ref. Read synchronously
    /// from `Repository::local_branches()` at construction, never from the
    /// async `item.upstream`: that field is `None` until the row pipeline lands
    /// and would otherwise lock the tab bar into a stale state.
    pub has_upstream: bool,
    /// Whether `[commit.generation]` summaries are configured.
    pub summaries_enabled: bool,
    /// Live diff-content signals shared with the collect handler. The frozen
    /// `item` snapshot cannot carry updates that land after the skeleton.
    pub local_content: LocalContentSlot,
    /// Set when an `alt-x` removal kept this row's branch and morphed the row to
    /// `/ branch` in place: [`PickerRow::output`] then yields the bare branch
    /// name (a branch-only row) instead of the worktree path. Shared with the
    /// row's [`MorphHandle`], which the `alt-x` remover flips when the worktree is
    /// removed but its branch kept.
    pub morphed: Arc<AtomicBool>,
}

impl PickerRow {
    /// Key for every preview-cache read and notifier record.
    pub(super) fn preview_key(&self) -> PickerRowId {
        self.subject.id()
    }
}

impl SkimItem for PickerRow {
    fn text(&self) -> Cow<'_, str> {
        // branch + path (stable), then the live PR/MR tokens (reference, title,
        // author) from the current `pr_status` slot, then the gutter glyph last.
        // Read live so a PR filters by number/title/author as soon as the CI
        // fetch lands them — the same fields a `--prs` row carries.
        let mut text = self.search_base.clone();
        if let Some(Some(status)) = &*self.pr_status.lock().unwrap()
            && let Some(reference) = status.number
        {
            push_pr_search_tokens(
                &mut text,
                reference,
                status.title.as_deref(),
                status.author.as_deref(),
            );
        }
        text.push(' ');
        text.push(self.gutter);
        Cow::Owned(text)
    }

    fn display(&self, context: DisplayContext) -> Line<'_> {
        // Clone-under-lock so the parser's input outlives the guard;
        // `ansi_to_line` returns an owned `Line<'static>`.
        let snapshot = self.rendered.lock().unwrap().clone();
        anchor_faint_under_selection(ansi_to_line(&snapshot), &context)
    }

    fn output(&self) -> Cow<'_, str> {
        // An `alt-x` morph turned this worktree row into a branch-only row: its
        // selection token is the bare branch name, like any branch row (so a
        // later switch/`alt-x` treats it as a branch, and `alt-y` finds it under
        // the re-keyed token). Listed PR/MR rows have no local checkout, so
        // they never morph.
        if let Some(local) = self.subject.local()
            && local.morphed.load(Ordering::Relaxed)
        {
            return Cow::Owned(self.branch_name.clone());
        }
        // Precomputed at construction (a worktree-path/branch token, or `pr:N`);
        // see `output_token`. Distinct from `preview_key`.
        Cow::Borrowed(&self.output_token)
    }

    fn preview(&self, context: PreviewContext<'_>) -> ItemPreview {
        // The mode is the only render input that comes from outside the item
        // (it's per-process picker state); everything else is derived in
        // `render_preview`, which takes the mode explicitly so it's testable
        // without touching that global state.
        let default_mode = if self.subject.local().is_some() {
            PreviewMode::UnifiedDiff
        } else {
            PreviewMode::Pr
        };
        let mut mode = PreviewStateData::read_mode_for(default_mode);
        if let Some(forward) = PreviewStateData::take_cycle_request() {
            mode = self.tab_availability().cycle_from(mode, forward);
            PreviewStateData::select_mode(mode);
        }
        // Record what this (selected) row is showing *before* reading the cache,
        // so a background fill that lands right after a miss still finds the key
        // set and pokes a repaint (see `PreviewNotifier`). Keyed by
        // `preview_cache_key` so the awaited key matches the typed identity and
        // width the background fill writes. skim reports the pane's width
        // border included; the text width is what renderers wrap to.
        let width = PreviewStateData::text_width(context.width);
        let cache_key = preview_cache_key(self.preview_key(), mode, width);
        self.notifier.note_awaiting(&cache_key);
        // A miss on a local-git tab means the placeholder below would sit
        // until background precompute reaches this (row, mode) — in a large
        // repo, seconds. Ask the demand worker to compute it now; the fill
        // then repaints via the awaited key recorded above. A morphed row is
        // excluded like in `output()`: its frozen item still points at the
        // worktree the alt-x removal is deleting, and a compute from it
        // would cache an actively wrong pane under the kept branch. (Best
        // effort: a request parked in the instant before the morph is still
        // served from the frozen item.) A row an `alt-r` rebuild superseded
        // is refused at the channel via the spawn token it posts.
        if let Some(local) = self.subject.local()
            && mode.is_local_git()
            && !local.morphed.load(Ordering::Relaxed)
            && !self.preview_cache.contains_key(&cache_key)
        {
            local.demand.request(
                Arc::clone(&local.item),
                mode,
                (width, context.height),
                local.spawn_gen.clone(),
            );
        }
        let preview = self.render_preview(mode, width, context.height);
        ItemPreview::AnsiText(if PreviewStateData::is_colorless() {
            strip_sgr_colors(&preview)
        } else {
            preview
        })
    }
}

/// The `pr` tab's state for a worktree row, derived from the row's live CI
/// status slot ([`PickerRow::pr_status`]).
enum PrPreview {
    /// The live CI fetch hasn't reported for this branch yet, and no cache
    /// primed it — the tab shows a "fetching" hint rather than claiming the
    /// branch has no PR.
    Loading,
    /// The fetch reported no PR (no CI, or a branch workflow with no PR/MR
    /// number) — the tab dims and shows "… has no PR".
    NoPr,
    /// The branch has a PR/MR. The `PrRef` rides alongside the status so the
    /// reference is structurally guaranteed (a status with no `number` is
    /// `NoPr`, not `HasPr`) — `render_pr_pane_body` needs no fallback.
    HasPr(PrRef, PrStatus),
}

/// The three states the `pr` and `comments` tabs branch on, read from a live
/// `pr_status` slot value without cloning the status. The discriminant mirrors
/// [`PickerRow::pr_preview`] exactly. The `comments` pane is byte-identical
/// within `HasPr` (its thread is row-keyed and surfaced by `notify_filled`),
/// so the collect handler re-renders that tab on a *presence* change, not on
/// every `pr_status` field — re-running it for an unchanged body would only
/// reset the user's scroll. See [`PreviewNotifier`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PrPresence {
    Loading,
    NoPr,
    HasPr,
}

/// The [`PrPresence`] a live `pr_status` slot value resolves to — the same
/// three-way split [`PickerRow::pr_preview`] renders.
pub(super) fn pr_presence(pr_status: &Option<Option<PrStatus>>) -> PrPresence {
    match pr_status {
        None => PrPresence::Loading,
        Some(None) => PrPresence::NoPr,
        Some(Some(status)) if status.number.is_some() => PrPresence::HasPr,
        Some(Some(_)) => PrPresence::NoPr,
    }
}

/// Whether the PR-backed tabs have content for the current live status. They
/// stay available while loading and dim together once the fetch reports no PR.
fn pr_tab_available(pr_status: &PrStatusSlot) -> bool {
    match &*pr_status.lock().unwrap() {
        None => true,
        Some(None) => false,
        Some(Some(status)) => status.number.is_some(),
    }
}

/// Whether two live `pr_status` slot values render the *same* `pr` pane. Equal
/// under the `PrStatus` derive means identical; the pane ignores two fields —
/// `is_priming` (a list-cell dim hint [`render_pr_pane_body`] never reads) and
/// `updated_at` (the comments-cache key, also never shown in the pane) — so a
/// cache-prime→live flip that only changes those is not a pane change and must
/// not re-run the preview (which would reset its scroll). Every other field
/// (CI badge, title, body, review, comment count, …) shows in the pane, so any
/// of them differing is a real change. The lone change-path clone keeps the
/// no-change case (the common repeated `on_update`) allocation-free.
pub(super) fn pr_status_pane_eq(
    a: &Option<Option<PrStatus>>,
    b: &Option<Option<PrStatus>>,
) -> bool {
    match (a, b) {
        (Some(Some(x)), Some(Some(y))) => {
            x == y
                || PrStatus {
                    is_priming: y.is_priming,
                    updated_at: y.updated_at.clone(),
                    ..x.clone()
                } == *y
        }
        _ => a == b,
    }
}

/// Live, content-aware availability for the local-checkout tabs whose pane is a
/// diff — `unified_diff`, `working_tree`, `branch_diff`, and `upstream`. Each tab dims once its
/// diff is *known* empty, the same way the `pr` tab dims once the fetch reports
/// no PR (see [`pr_tab_available`]).
///
/// The diff emptiness is async (the `counts` / `upstream` / `working_tree_status`
/// fields are `None` at skeleton and land via the list pipeline), so each signal
/// is `Option<bool>`: `None` while loading, `Some(has_content)` once known. A tab
/// stays available while its signal is `None` — we don't dim before we know it's
/// empty — and dims when the signal resolves to "no content". Working,
/// committed, remote, and summary signals mirror their panes. The complete
/// diff uses the conservative union of working + committed signals: opposing
/// changes can cancel in its net diff, but we never dim a potentially non-empty
/// pane before computing it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct LocalContent {
    /// `working_tree`: staged, unstaged, or untracked changes exist. Matches the
    /// pane's temporary-index `git diff-index HEAD`. `Some(false)` for a
    /// branch-only row (no working tree to diff).
    working_tree: Option<bool>,
    /// Tracked working-tree changes exist. The Summary pane's existing
    /// combined-diff source uses `git diff-index HEAD` on the real index, which intentionally
    /// excludes untracked files, so its availability must not reuse the
    /// untracked-inclusive `working_tree` signal above.
    summary_working_tree: Option<bool>,
    /// `branch_diff`: the branch has commits ahead of the mainline tip
    /// (`counts.ahead > 0`), or it is an orphan (no merge base — see
    /// [`Self::from_item`]). `counts` is the ahead/behind task's answer, measured
    /// against the **upstream-aware** comparison base
    /// (`TaskContext::comparison_base` — the upstream ref when the local default
    /// lags it), so a stale fork default doesn't inflate it. The branch-diff and
    /// summary panes diff against the **same** base
    /// (`Repository::branch_diff_spec`), so the dimmed tab and the pane agree
    /// even on a fork whose local default lags upstream.
    branch_diff: Option<bool>,
    /// `upstream`: the branch is ahead of or behind its tracking ref. Combined
    /// with the synchronous `has_upstream` floor (no tracking ref dims the tab
    /// immediately, with no loading window); this only narrows a *present*
    /// upstream from "available" to "dim" once it's known to be up to date.
    upstream_diverged: Option<bool>,
}

impl LocalContent {
    /// Read the content signals off a row's `ListItem`. Called from the collect
    /// handler each time a row updates, then stored in the row's live slot.
    pub(super) fn from_item(item: &ListItem) -> Self {
        let (working_tree, summary_working_tree) = match item.worktree_data() {
            // A real worktree: every change the temporary-index pane includes,
            // plus the tracked-only subset the Summary pane consumes.
            Some(data) => (
                data.working_tree_status
                    .map(|s| s.staged || s.modified || s.renamed || s.deleted || s.untracked),
                data.working_tree_status
                    .map(|s| s.staged || s.modified || s.renamed || s.deleted),
            ),
            // Branch-only row: no working tree, so nothing to diff.
            None => (Some(false), Some(false)),
        };
        Self {
            working_tree,
            summary_working_tree,
            // Commits ahead of the upstream-aware comparison base (see the
            // `branch_diff` field doc). An orphan has no merge base with the
            // default, so its three-dot diff is ill-defined — keep the tab
            // available rather than dim a pane that may show content. `counts`
            // and `is_orphan` land together (one task), so when `counts` is
            // known `is_orphan` is too.
            branch_diff: item
                .counts
                .map(|c| c.ahead > 0 || item.is_orphan == Some(true)),
            upstream_diverged: item
                .upstream
                .as_ref()
                .map(|u| u.active().is_some_and(|a| a.ahead > 0 || a.behind > 0)),
        }
    }
}

/// Which preview tabs have renderable content for the selected row.
///
/// Empty tabs are dimmed in the bar. Skim computes a preview once per selection
/// and cannot re-query it mid-selection (see `loading_placeholder`). Two genuine
/// axes drive availability, and `--prs` touches neither — it only decides
/// whether a PR row is *listed* at all:
///
/// - The local-checkout tabs: the three subsidiary diff tabs (`working_tree` /
///   `branch_diff` / `upstream`) follow the row's live [`LocalContent`]
///   exactly; `unified_diff` uses the first two's conservative union,
///   since opposing working and committed changes can cancel only after its
///   net diff is computed. Tabs stay available while loading and dim once
///   known empty, the same shape as the `pr` tab. `upstream` also
///   carries a synchronous `has_upstream` floor (`Repository::local_branches()`),
///   so a branch with no tracking ref dims immediately with no loading window.
///   `summary` requires the process-wide `[commit.generation]` flag *and* a
///   non-empty combined diff — its pane's content source — so it uses the
///   `branch_diff` plus tracked-working signals and dims alongside the "no
///   changes to summarize" pane, not only when summaries are disabled. A
///   `--prs` row has no local checkout, so all five local tabs are empty.
/// - The PR-backed tabs: `pr` and `comments` are available together, gated by
///   `has_pr`. On a worktree row that's the live status slot (primed from the CI
///   cache, then refreshed by the `CiStatus` task — see
///   [`pr_tab_available`]): it dims once the fetch reports no
///   PR, and stays available while loading or with a PR. A `--prs` row always
///   has a PR, so both are available.
///
/// `comments` tracks `has_pr` on *every* row, so the comments tab behaves the
/// same whether the row is a worktree or a listed PR — only its content differs
/// where the data legitimately does (no local checkout). `log` is always
/// present (local `git log` on a worktree row, a background forge fetch on a
/// `--prs` row).
#[derive(Debug, Clone, Copy)]
pub(super) struct TabAvailability {
    working_tree: bool,
    branch_diff: bool,
    upstream: bool,
    summary: bool,
    pr: bool,
}

impl TabAvailability {
    /// A worktree-backed row: diff tabs follow the live [`LocalContent`] plus
    /// the `has_upstream` floor; PR-backed tabs follow the live PR status (see
    /// [`pr_tab_available`]). Derived tabs are handled by [`Self::contains`].
    pub(super) fn worktree(
        content: LocalContent,
        has_upstream: bool,
        summaries_enabled: bool,
        has_pr: bool,
    ) -> Self {
        let working_tree = content.working_tree.unwrap_or(true);
        let summary_working_tree = content.summary_working_tree.unwrap_or(true);
        let branch_diff = content.branch_diff.unwrap_or(true);
        Self {
            working_tree,
            branch_diff,
            upstream: has_upstream && content.upstream_diverged.unwrap_or(true),
            summary: summaries_enabled && (summary_working_tree || branch_diff),
            pr: has_pr,
        }
    }

    /// A listed PR/MR row (`--prs`): no local checkout, so the local-checkout
    /// tabs are empty; it always has a PR, so the `pr` and `comments` tabs are
    /// available and the `log` tab loads in the background (see
    /// `prs::compute_pr_log`). The differences from a worktree row are only the
    /// genuine data ones — no local checkout, and a PR that's always present.
    pub(super) fn listed_pr() -> Self {
        Self {
            working_tree: false,
            branch_diff: false,
            upstream: false,
            summary: false,
            pr: true,
        }
    }

    /// Whether `mode` has content for this row. Empty tabs remain directly
    /// selectable with Alt-N, but sequential cycling skips them.
    fn contains(self, mode: PreviewMode) -> bool {
        match mode {
            PreviewMode::UnifiedDiff => self.working_tree || self.branch_diff,
            PreviewMode::WorkingTree => self.working_tree,
            PreviewMode::BranchDiff => self.branch_diff,
            PreviewMode::Log => true,
            PreviewMode::UpstreamDiff => self.upstream,
            PreviewMode::Summary => self.summary,
            PreviewMode::Pr | PreviewMode::Comments => self.pr,
        }
    }

    /// The next available tab in the requested direction. `log` is always
    /// available, so the bounded walk always finds a tab.
    pub(super) fn cycle_from(self, current: PreviewMode, forward: bool) -> PreviewMode {
        let mut candidate = current;
        for _ in 0..8 {
            candidate = if forward {
                candidate.next()
            } else {
                candidate.prev()
            };
            if self.contains(candidate) {
                return candidate;
            }
        }
        current
    }
}

/// One preview tab's identity: its `alt-N` digit, label, and whether it's the
/// active mode / has content for the current row. Built once, then rendered
/// full or compact depending on the pane width.
struct Tab {
    number: u8,
    label: &'static str,
    is_active: bool,
    has_content: bool,
}

impl Tab {
    /// Style the text that speaks for this tab — its label, or in the compact
    /// bar the bare digit that replaces one — with the bar's two signals (see
    /// [`render_preview_tabs`]): brightness carries availability (normal = has
    /// content, dim = empty for this row) and underline carries the active tab.
    /// Bold reinforces an active tab that has content. An active-but-empty tab
    /// takes the underline alone, because `[2m[1m` leaves the terminal to pick
    /// one intensity and the dim is the signal worth keeping.
    fn styled(&self, text: &str) -> String {
        match (self.has_content, self.is_active) {
            (true, true) => cformat!("<bold,underline>{}</>", text),
            (true, false) => text.to_string(),
            (false, true) => cformat!("<dim,underline>{}</>", text),
            (false, false) => cformat!("<dim>{}</>", text),
        }
    }
}

/// Longest preview body handed to skim, in lines.
///
/// skim scrolls the pane through ratatui's `Paragraph::scroll`, whose offset is
/// a `u16` (`render_text` in skim 5.7.0's `src/tui/preview.rs` clamps with
/// `u16::try_from(self.scroll_y).unwrap_or(u16::MAX)`), so a body over 65,535
/// lines renders a tail the user can never scroll to and is given no sign of.
/// A branch diff against the default branch on a long-lived branch clears that on its
/// own. The cap sits under the ceiling rather than at it because the body isn't
/// the whole pane: the tab bar and this notice ride above it and count toward
/// the same total.
///
/// Through skim 5.6.6 the same ceiling was a `u16` line *count* that skim
/// `unwrap()`ed, so an oversized body aborted the process instead — the picker
/// painted, then died once the preview landed (#3958). 5.7.0 widened
/// `total_lines` to `usize`, leaving the scroll offset as the live limit.
const MAX_PREVIEW_LINES: usize = 60_000;

/// Cap a preview body at [`MAX_PREVIEW_LINES`], returning the body to render
/// and, when it was cut, the notice that says so.
///
/// The notice goes above the body rather than at the cut, where 60,000 lines of
/// scrolling separate it from the reader.
fn cap_preview_lines(mut body: String) -> (String, Option<String>) {
    // The line that ends the budget: everything through its newline is kept.
    let Some((last_newline, _)) = body.match_indices('\n').nth(MAX_PREVIEW_LINES - 1) else {
        return (body, None);
    };
    let keep = last_newline + 1;
    if keep == body.len() {
        // Exactly the budget, newline-terminated — nothing to cut, nothing to say.
        return (body, None);
    }
    body.truncate(keep);
    (
        body,
        Some(cformat!(
            "{INFO_SYMBOL} <dim>Preview truncated to {MAX_PREVIEW_LINES} lines</>\n"
        )),
    )
}

/// Render the preview tab bar, shared by worktree rows and `--prs` rows.
///
/// Every full-form tab keeps its `N: label` text — only the formatting varies,
/// so the accelerators stay discoverable. The **label** carries two
/// **orthogonal** signals: **brightness** says whether the tab is selectable
/// (normal = has content, dim = empty for this row — see `TabAvailability`),
/// and **underline** marks the active mode. The two compose independently, so
/// an active-but-empty label (dim, underlined) stays distinct both from an
/// inactive-empty one (dim) and from an active label that has content (bold,
/// underlined) — the selected tab is always identifiable even when it has
/// nothing to show (its pane, e.g. "… has no PR", says the rest).
///
/// The accelerator digit and the [`TAB_DIVIDER`]s stay out of it: `alt-N` opens
/// any tab whatever the row holds, so a digit that dimmed would describe the
/// label beside it rather than the key, and dividers that didn't dim would be
/// the brightest thing left on a row whose labels are mostly empty.
///
/// Underline is the one attribute this pane spends twice —
/// [`pr_pane::url_line`] underlines a URL a few rows below the bar — and that's
/// a decision rather than an oversight: nothing in a preview is clickable, so
/// neither underline is marking a link, and the alternatives cost more. Reverse
/// video cancels the dim it would have to compose with, and a leading glyph
/// shifts every later tab's column as the active one moves.
///
/// **Width adaptation.** skim renders previews with wrapping off (its default),
/// so a tab bar wider than `width` would truncate on the right — and the `pr` /
/// `comments` tabs, exactly the ones with content on a `--prs` row, sit at that
/// end. When the eight full-form tabs don't fit, the bar falls back to a compact
/// form (`1 2: log 3 …`): every accelerator digit stays visible, but only the
/// active tab keeps its label. An inactive tab is then a bare digit with no
/// label to carry the signals, so there the digit takes the label's styling —
/// empty digits dim, and the active tab's label still bolds and underlines — so
/// navigation works at any width. `width` is the preview pane width skim
/// reports.
pub(super) fn render_preview_tabs(
    mode: PreviewMode,
    avail: TabAvailability,
    width: usize,
) -> String {
    let reset = Reset;

    let tabs = [
        (1, "diff", PreviewMode::UnifiedDiff),
        (2, "working", PreviewMode::WorkingTree),
        (3, "committed", PreviewMode::BranchDiff),
        (4, "log", PreviewMode::Log),
        (5, "remote⇅", PreviewMode::UpstreamDiff),
        (6, "summary", PreviewMode::Summary),
        (7, "pr", PreviewMode::Pr),
        (8, "comments", PreviewMode::Comments),
    ]
    .map(|(number, label, tab_mode)| Tab {
        number,
        label,
        is_active: mode == tab_mode,
        has_content: avail.contains(tab_mode),
    });

    // Prefer the full bar; fall back to compact only when it would overflow the
    // pane (`visual_width` measures the styled string with ANSI stripped).
    let full = render_tab_row_full(&tabs, reset);
    let bar = if visual_width(&full) <= width {
        full
    } else {
        render_tab_row_compact(&tabs, reset)
    };

    // Controls use dim cyan to distinguish from the white tabs above.
    // The tab numbers above are the alt-N accelerators (bare digits type
    // into the query); Tab/shift-tab cycle the same tabs.
    //
    // Order: primary action (Enter), preview navigation (ctrl-u/d scroll, then
    // the Tab/alt-1…8 accelerators), then row actions, with Esc last.
    //
    // The controls line is intentionally NOT width-managed: skim clips it on the
    // right on a narrow pane, but it's only a reminder. Note the trade-off of
    // this order: the row actions (alt-c/x/y/o/r/p) now trail and clip first, and
    // unlike the preview accelerators they are not duplicated in the (width-
    // managed) tab bar above — so on a narrow pane the only on-screen reminder of
    // them can clip away.
    let controls = cformat!(
        "<dim,cyan>Enter: switch | ctrl-u/d: scroll | Tab/alt-1…8: preview | alt-c: create | alt-x: remove | alt-y: copy | alt-o: open | alt-r: refresh | alt-p: toggle | Esc: cancel</>"
    );

    // Each tab/segment already ends with a full reset (so styling never bleeds
    // into the dividers or preview content); `{reset}` here only closes the
    // controls line's dim-cyan span.
    format!("{bar}\n{controls}{reset}\n\n")
}

/// The separator between full-form tabs, dim so the labels are what the bar
/// reads as. A constant because the bar's reset invariant is stated against it
/// (`test_render_preview_tabs_ansi_codes` splits on it).
///
/// It closes its dim with the SGR 22 that `</>` emits rather than with a full
/// reset — unlike the pane's other styled runs (see `pr_pane::branch_line`),
/// it sits between two tabs that each end at one, so its own span is all it has
/// to clear.
const TAB_DIVIDER: &str = cstr!("<dim> | </>");

/// Full tab bar: `N: ` then the label styled by [`Tab::styled`], tabs joined by
/// [`TAB_DIVIDER`].
fn render_tab_row_full(tabs: &[Tab], reset: Reset) -> String {
    tabs.iter()
        .map(|t| format!("{}: {}{reset}", t.number, t.styled(t.label)))
        .collect::<Vec<_>>()
        .join(TAB_DIVIDER)
}

/// Compact tab bar for narrow panes: just the digits, space-separated, with the
/// active tab keeping its label (`1 2: log 3 …`). Styling is [`Tab::styled`]'s,
/// so both signals survive and every accelerator stays visible — only the
/// inactive labels drop.
fn render_tab_row_compact(tabs: &[Tab], reset: Reset) -> String {
    tabs.iter()
        .map(|t| {
            if t.is_active {
                format!("{}: {}{reset}", t.number, t.styled(t.label))
            } else {
                format!("{}{reset}", t.styled(&t.number.to_string()))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The sole `pr`-tab pane renderer, shared by worktree rows and listed `--prs`
/// rows (both feed it a [`PrStatus`] — live from the CI fetch for a worktree
/// row, pre-filled via `PrEntry::display_status` for a `--prs` row). Renders
/// the reference + title header, cyan all-caps labeled metadata (the branch
/// bold, the author, draft state, the url underlined), and the description as
/// markdown via the shared [`pr_pane`] helpers. Any field a status doesn't
/// carry (an older cache entry, a forge that doesn't expose it) is skipped, the
/// header falling back to reference-only.
///
/// The `comments` line shows only the count; the full thread is the `comments`
/// tab's own background fetch (see [`PickerRow::render_comments_pane`]).
/// A PR with no comments carries `None` (zero is flattened at the mapping
/// boundary), so the line is skipped.
///
/// `width` is the live preview-pane width, used to wrap the markdown body.
fn render_pr_pane_body(branch: &str, pr_ref: PrRef, status: &PrStatus, width: usize) -> String {
    let title = status.title.as_deref().filter(|t| !t.is_empty());
    let mut out = pr_pane::header(pr_ref, title);
    out.push_str(&pr_pane::branch_line(branch));
    if let Some(author) = status.author.as_deref().filter(|a| !a.is_empty()) {
        out.push_str(&pr_pane::metadata_line("author", &format!("@{author}")));
    }
    if status.review_state == Some(ReviewState::Draft) {
        let reset = Reset;
        out.push_str(&pr_pane::metadata_line(
            "state",
            &cformat!("<yellow>draft</>{reset}"),
        ));
    }
    if let Some(url) = &status.url {
        out.push_str(&pr_pane::url_line(url));
    }
    if let Some(count) = status.comment_count {
        out.push_str(&pr_pane::metadata_line("comments", &count.to_string()));
    }
    if let Some(body) = status.body.as_deref() {
        out.push_str(&pr_pane::description(body, width));
    }
    out
}

impl PickerRow {
    /// Render the full preview pane (tab bar + mode content) for an explicit
    /// `mode`. Split out of [`SkimItem::preview`] so the dispatch — including
    /// the `pr` tab's `render_pr_pane` call — is testable with a given mode
    /// rather than the process-wide picker mode.
    fn render_preview(&self, mode: PreviewMode, width: usize, height: usize) -> String {
        let avail = self.tab_availability();
        let body = match mode {
            // The PR-backed tabs read the same `pr_status` slot for both row
            // kinds: `pr` renders from it, `comments` reads the background-fetched
            // thread when the row has a PR (always, for a `--prs` row).
            PreviewMode::Pr => self.render_pr_pane_cached(width),
            PreviewMode::Comments => self.render_comments_pane(width),
            // The local-checkout tabs (complete diff/working-tree/log/
            // branch-diff/upstream/summary) compute locally for a local row; a `--prs` row has no
            // checkout, so its `log` loads from the forge and the rest point at
            // the `pr` tab (see `render_listed_pr_mode`).
            _ => match self.subject.local() {
                Some(_) => self.preview_for_mode(mode, width, height),
                None => self.render_listed_pr_mode(mode, width),
            },
        };
        // Every pane converges here, so the cap sits here too — a `comments`
        // thread or a forge `log` reaches skim by the same route a diff does.
        let (body, notice) = cap_preview_lines(body);
        let mut result = render_preview_tabs(mode, avail, width);
        if let Some(notice) = notice {
            result.push_str(&notice);
        }
        result.push_str(&body);
        result
    }

    /// Derive the `pr` tab's state from the row's live `pr_status` slot. The
    /// slot is primed from the CI cache at skeleton time and overwritten as the
    /// `CiStatus` task reports: `None` = no result yet (Loading); `Some(None)`,
    /// or a status carrying no PR/MR `number` (a bare branch workflow), = no PR;
    /// a status with a `number` = a real PR.
    fn pr_preview(&self) -> PrPreview {
        match &*self.pr_status.lock().unwrap() {
            None => PrPreview::Loading,
            Some(None) => PrPreview::NoPr,
            Some(Some(status)) => match status.number {
                Some(pr_ref) => PrPreview::HasPr(pr_ref, status.clone()),
                None => PrPreview::NoPr,
            },
        }
    }

    /// The same live availability used by the tab bar and sequential cycling.
    fn tab_availability(&self) -> TabAvailability {
        match self.subject.local() {
            Some(local) => TabAvailability::worktree(
                *local.local_content.lock().unwrap(),
                local.has_upstream,
                local.summaries_enabled,
                pr_tab_available(&self.pr_status),
            ),
            None => TabAvailability::listed_pr(),
        }
    }

    /// Render the `pr` pane, memoized in the shared `preview_cache` so repeated
    /// `preview()` calls (every keystroke while the tab is active) don't re-run
    /// the markdown render of the body. The other modes are pre-computed into
    /// this same cache by the orchestrator; the `pr` pane is filled lazily here
    /// instead because its inputs aren't known at skeleton time — they stream in
    /// on the `CiStatus` task. The entry is invalidated so a cache hit always
    /// matches the current PR data: for a worktree row, `on_update` removes it
    /// whenever the live `pr_status` slot changes (fetch lands, manual refresh);
    /// for a `--prs` row, whose slot is static, `prs::listed_pr_row` removes it
    /// when the row is (re)built on an `alt-r` reload.
    pub(super) fn render_pr_pane_cached(&self, width: usize) -> String {
        let key = preview_cache_key(self.preview_key(), PreviewMode::Pr, width);
        if let Some(cached) = self.preview_cache.get(&key) {
            return cached.value().clone();
        }
        let rendered = self.render_pr_pane(self.pr_preview(), width);
        self.preview_cache.insert(key, rendered.clone());
        rendered
    }

    /// Render the `pr` tab's pane from the derived [`PrPreview`] state. `width`
    /// is the live preview-pane width, threaded to wrap the description markdown.
    fn render_pr_pane(&self, pr: PrPreview, width: usize) -> String {
        let reset = Reset;
        let branch = self.branch_name.as_str();
        match pr {
            PrPreview::Loading => {
                cformat!("{HINT_SYMBOL} <dim>Fetching PR status for {branch}…</>\n")
            }
            PrPreview::NoPr => {
                cformat!("{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has no PR\n")
            }
            PrPreview::HasPr(pr_ref, status) => render_pr_pane_body(branch, pr_ref, &status, width),
        }
    }

    /// The `comments` tab's pane on a worktree row — identical in behavior to a
    /// `--prs` row's comments tab. When the branch has an open PR, the thread is
    /// fetched in the background (spawned from `progressive_handler`'s
    /// `on_update`/`on_skeleton` once the CI fetch surfaces the PR) and read here
    /// from the shared cache, keyed by canonical row identity; a miss is the
    /// in-flight window and shows the same loading placeholder a `--prs` row's
    /// tab does. No PR — or a CI fetch that hasn't resolved yet — mirrors the
    /// `pr` tab's empty/loading states, so the two PR-backed tabs stay consistent. The
    /// background fetch renders at the preview width, so this reads it back
    /// without re-wrapping (via `cached_or_loading`).
    fn render_comments_pane(&self, width: usize) -> String {
        let reset = Reset;
        let branch = self.branch_name.as_str();
        match self.pr_preview() {
            // The CI fetch hasn't reported yet — we don't know whether there's a
            // PR to fetch comments for. Mirror the `pr` tab's loading state.
            // (A `--prs` row's static slot is always `HasPr`, so it never lands
            // here.)
            PrPreview::Loading => {
                cformat!("{HINT_SYMBOL} <dim>Fetching PR status for {branch}…</>\n")
            }
            PrPreview::NoPr => {
                cformat!("{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has no PR\n")
            }
            PrPreview::HasPr(..) => self.cached_or_loading(PreviewMode::Comments, width),
        }
    }

    /// Read a deferred forge-fetch tab's pane from the shared cache (keyed by
    /// the row's [`Self::preview_key`]), or a loading placeholder on a miss. The
    /// background fetch (worktree rows' `comments`, `--prs` rows' `log`/
    /// `comments`) writes the same key, and the orchestrator pokes a repaint
    /// once it lands.
    pub(super) fn cached_or_loading(&self, mode: PreviewMode, width: usize) -> String {
        self.preview_cache
            .get(&preview_cache_key(self.preview_key(), mode, width))
            .map(|v| v.value().clone())
            .unwrap_or_else(|| super::prs::pr_deferred_loading(mode))
    }

    /// Non-PR-tab content for a listed `--prs` row (no local checkout): the
    /// `log` tab loads commits in the background and reads from the cache; the
    /// local-only tabs (complete diff, working-tree, branch-diff, upstream, summary) have no
    /// PR equivalent, so they point the user at the `pr` tab.
    fn render_listed_pr_mode(&self, mode: PreviewMode, width: usize) -> String {
        match mode {
            PreviewMode::Log => self.cached_or_loading(PreviewMode::Log, width),
            _ => super::prs::pr_row_empty_placeholder(),
        }
    }

    /// Render preview for the given mode with specified dimensions.
    ///
    /// Pure cache read: skim invokes `preview()` synchronously while drawing
    /// the preview pane, so any blocking here gates the render. Background
    /// tasks populate the cache out-of-band; a miss returns a placeholder, and
    /// the orchestrator pokes a repaint for the awaited key once the fill lands
    /// (see [`PreviewNotifier`]).
    fn preview_for_mode(&self, mode: PreviewMode, width: usize, _height: usize) -> String {
        // Reached only for a worktree row (the `Some(_)` arm in `render_preview`),
        // so the key is the canonical local identity the orchestrator
        // precomputes under.
        let cache_key = preview_cache_key(self.preview_key(), mode, width);
        let content = self
            .preview_cache
            .get(&cache_key)
            .map(|v| v.value().clone())
            .unwrap_or_else(|| Self::loading_placeholder(mode));

        match mode {
            // Summary post-processing is cheap (string formatting, no subprocess).
            // Applied at display time because `generate_summary_for_item` produces
            // raw LLM output.
            PreviewMode::Summary => super::summary::render_summary(&content, width),
            _ => content,
        }
    }

    /// Placeholder shown while a background task is still computing the preview
    /// for this mode. The pane fills in on its own once the compute lands — the
    /// orchestrator pokes a repaint for the awaited key (see [`PreviewNotifier`])
    /// — so the placeholder just states what's loading.
    pub(super) fn loading_placeholder(mode: PreviewMode) -> String {
        let (verb, label) = match mode {
            PreviewMode::UnifiedDiff => ("Loading", "complete diff"),
            PreviewMode::WorkingTree => ("Loading", "working-tree diff"),
            PreviewMode::BranchDiff => ("Loading", "branch diff"),
            PreviewMode::Log => ("Loading", "log"),
            PreviewMode::UpstreamDiff => ("Loading", "upstream diff"),
            PreviewMode::Summary => ("Generating", "summary"),
            // `preview()` routes the PR-backed tabs around this path: `pr` renders
            // from the cached `pr_status` via `render_pr_pane`, and `comments`
            // through `render_comments_pane` (which uses the `--prs` rows' shared
            // `pr_deferred_loading` for its own in-flight placeholder), so neither
            // reaches here.
            PreviewMode::Pr => unreachable!("pr tab renders via render_pr_pane"),
            PreviewMode::Comments => {
                unreachable!("comments tab renders via render_comments_pane")
            }
        };
        cformat!("{HINT_SYMBOL} <dim>{verb} {label}…</>\n")
    }

    /// Compute preview and apply pager for diff modes. Returns the
    /// display-ready string and (for Log) whether the disk cache was a
    /// hit — the orchestrator uses the flag to schedule a background
    /// refresh.
    ///
    /// Both the inline cache-miss path and background pre-computation use this so
    /// that the cache always stores display-ready content (no pager subprocess
    /// needed at render time).
    pub(super) fn compute_and_page_preview(
        repo: &Repository,
        item: &ListItem,
        mode: PreviewMode,
        width: usize,
        height: usize,
    ) -> (String, bool) {
        match mode {
            PreviewMode::UnifiedDiff => (
                Self::page_diff(
                    repo,
                    Self::compute_unified_diff_preview(repo, item, width),
                    width,
                ),
                false,
            ),
            PreviewMode::WorkingTree => (
                Self::page_diff(
                    repo,
                    Self::compute_working_tree_preview(repo, item, width),
                    width,
                ),
                false,
            ),
            PreviewMode::Log => Self::compute_log_preview(repo, item, width, height),
            PreviewMode::BranchDiff => (
                Self::page_diff(
                    repo,
                    Self::compute_branch_diff_preview(repo, item, width),
                    width,
                ),
                false,
            ),
            PreviewMode::UpstreamDiff => (
                Self::page_diff(
                    repo,
                    Self::compute_upstream_diff_preview(repo, item, width),
                    width,
                ),
                false,
            ),
            PreviewMode::Summary => (Self::loading_placeholder(PreviewMode::Summary), false),
            // PR and comments previews never precompute on worktree rows (no
            // git/LLM work) — the orchestrator never spawns these modes, and
            // `preview()` renders them directly (cached `pr_status` / the
            // `--prs`-only pointer).
            PreviewMode::Pr => unreachable!("pr tab is never precomputed"),
            PreviewMode::Comments => unreachable!("comments tab is never precomputed"),
        }
    }

    fn page_diff(repo: &Repository, content: String, width: usize) -> String {
        if let Some(pager_cmd) = diff_pager(repo) {
            pipe_through_pager(&content, pager_cmd, width)
        } else {
            content
        }
    }

    fn worktree_diff_state(repo: &Repository, path: &std::path::Path) -> WorktreeDiffState {
        let Ok(status) = repo.worktree_at(path).status_porcelain_cached() else {
            return WorktreeDiffState::Unknown;
        };
        if status.is_empty() {
            WorktreeDiffState::Clean
        } else if worktrunk::git::porcelain_entries_z(&status).any(|line| line.starts_with(b"?? "))
        {
            WorktreeDiffState::HasUntracked
        } else {
            WorktreeDiffState::TrackedOnly
        }
    }

    /// Compute a live worktree diff. Porcelain selects the cheapest path, but
    /// never supplies the diff itself: tracked-only changes diff against the
    /// real index, while untracked or unknown state uses a temporary index so
    /// untracked files are included without touching the real index.
    fn compute_live_worktree_diff(
        repo: &Repository,
        path: &std::path::Path,
        base: &str,
        width: usize,
        state: WorktreeDiffState,
    ) -> anyhow::Result<Option<String>> {
        let worktree = repo.worktree_at(path);
        match state {
            WorktreeDiffState::Clean => Ok(None),
            WorktreeDiffState::TrackedOnly => {
                worktree.prepare_diff(base).capture_stat_and_patch(width)
            }
            WorktreeDiffState::HasUntracked | WorktreeDiffState::Unknown => worktree
                .temp_index_with_untracked()?
                .prepare_diff(base)
                .capture_stat_and_patch(width),
        }
    }

    fn unavailable_diff(branch: &str, label: &str) -> String {
        let reset = Reset;
        cformat!(
            "{WARNING_SYMBOL}{reset} Could not load the {label} for <bold>{branch}</>{reset}\n"
        )
    }

    /// Compute Tab 1: one net diff from the comparison base to the worktree,
    /// including committed, staged, unstaged, and untracked changes.
    fn compute_unified_diff_preview(repo: &Repository, item: &ListItem, width: usize) -> String {
        let branch = item.branch_name();
        let Some(worktree_path) = item.worktree_path() else {
            // A branch-only row has no mutable worktree state, so its complete
            // diff is exactly the committed diff and can reuse that disk cache.
            return Self::compute_branch_diff_preview(repo, item, width);
        };
        // Collection asks for this same cached status. If the worktree is clean,
        // the complete view is exactly the committed view, so reuse its SHA-keyed
        // disk cache and skip the temporary index. A status failure falls through
        // to the diff itself, which may still succeed and is the better authority.
        let worktree_state = Self::worktree_diff_state(repo, worktree_path);
        if worktree_state == WorktreeDiffState::Clean {
            return Self::compute_branch_diff_preview(repo, item, width);
        }
        let reset = Reset;
        let Some(spec) = repo.branch_diff_spec(item.head()) else {
            return cformat!(
                "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has no comparison base for a complete diff\n"
            );
        };
        let Some(base) = spec.diff_base.as_deref() else {
            return Self::unavailable_diff(branch, "complete diff");
        };

        match Self::compute_live_worktree_diff(repo, worktree_path, base, width, worktree_state) {
            Ok(Some(diff)) => diff,
            Ok(None) => {
                let base_name = &spec.base_name;
                cformat!(
                    "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has no changes vs <bold>{base_name}</>{reset}\n"
                )
            }
            Err(error) => {
                log::debug!("Could not compute complete diff for {branch}: {error:#}");
                Self::unavailable_diff(branch, "complete diff")
            }
        }
    }

    /// Compute Tab 2: staged, unstaged, and untracked changes vs HEAD.
    fn compute_working_tree_preview(repo: &Repository, item: &ListItem, width: usize) -> String {
        let branch = item.branch_name();
        let Some(worktree_path) = item.worktree_path() else {
            let reset = Reset;
            return cformat!(
                "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} is branch only — press Enter to create worktree\n"
            );
        };

        let reset = Reset;
        let worktree_state = Self::worktree_diff_state(repo, worktree_path);
        if worktree_state == WorktreeDiffState::Clean {
            return cformat!(
                "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has no working-tree changes\n"
            );
        }
        match Self::compute_live_worktree_diff(repo, worktree_path, "HEAD", width, worktree_state) {
            Ok(Some(diff)) => diff,
            Ok(None) => cformat!(
                "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has no working-tree changes\n"
            ),
            Err(error) => {
                log::debug!("Could not compute working-tree diff for {branch}: {error:#}");
                Self::unavailable_diff(branch, "working-tree diff")
            }
        }
    }

    /// Compute Tab 3: Branch diff preview (line diffs vs the comparison base)
    ///
    /// Independent of `item.counts` — the empty-diff headline covers the
    /// ahead=0 case, so the preview is correct even before the list-row
    /// pipeline has populated counts.
    ///
    /// The base comes from [`Repository::branch_diff_spec`], which measures
    /// against the **upstream-aware comparison base** — the same ref the
    /// ahead/behind and branch-diff columns use — so a stale fork default
    /// can't show upstream commits as this branch's changes. Its resolved SHA
    /// keys the disk cache (stable across `git fetch`, which moves the *ref*
    /// but not the captured SHA), and orphan branches diff their full content
    /// against the empty tree.
    fn compute_branch_diff_preview(repo: &Repository, item: &ListItem, width: usize) -> String {
        let branch = item.branch_name();
        let reset = Reset;
        let Some(spec) = repo.branch_diff_spec(item.head()) else {
            return cformat!(
                "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has no commits ahead of main\n"
            );
        };

        // The cached entry is shared by every branch at this (base, head)
        // SHA pair, so the branch-named empty-diff headline renders here —
        // on the hit and miss paths alike — never into the cache.
        let render = |entry: &preview_cache::BranchDiffCacheEntry| match &entry.body {
            Some(body) => body.clone(),
            None => {
                let base_name = &spec.base_name;
                cformat!(
                    "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has no file changes vs <bold>{base_name}</>{reset}\n"
                )
            }
        };

        if let Some(cached) =
            preview_cache::read_branch_diff(repo, &spec.cache_sha, item.head(), width)
        {
            return render(&cached);
        }

        let Some(base) = spec.diff_base.as_deref() else {
            return Self::unavailable_diff(branch, "committed diff");
        };
        let body = match repo
            .prepare_diff(base, item.head())
            .capture_stat_and_patch(width)
        {
            Ok(body) => body,
            Err(error) => {
                log::debug!("Could not compute committed diff for {branch}: {error:#}");
                return Self::unavailable_diff(branch, "committed diff");
            }
        };
        let entry = preview_cache::BranchDiffCacheEntry { body };
        preview_cache::write_branch_diff(repo, &spec.cache_sha, item.head(), width, &entry);
        render(&entry)
    }

    /// Compute Tab 5: Upstream diff preview (ahead/behind vs tracking branch)
    ///
    /// Independent of `item.upstream` — `git rev-parse {branch}@{{u}}`
    /// probes existence (non-zero exit when `@{{u}}` is unresolvable) and
    /// also yields the upstream SHA for cache keying. The follow-up
    /// `rev-list --left-right --count` then runs against the resolved SHAs
    /// so the count and the cached diff agree on which upstream commit was
    /// in play.
    fn compute_upstream_diff_preview(repo: &Repository, item: &ListItem, width: usize) -> String {
        let branch = item.branch_name();
        let reset = Reset;

        let upstream_ref = format!("{branch}@{{u}}");
        let Ok(upstream_sha) = repo.rev_parse_commit(&upstream_ref) else {
            return cformat!(
                "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has no upstream tracking branch\n"
            );
        };
        let upstream_sha = upstream_sha.as_str();

        // Same sharing rule as the branch diff: the entry is keyed by SHAs
        // only, so every branch-named headline renders here from the cached
        // counts — on the hit and miss paths alike — never into the cache.
        let render = |entry: &preview_cache::UpstreamDiffCacheEntry| {
            if let Some(body) = &entry.body {
                return body.clone();
            }
            let (ahead, behind) = (entry.ahead, entry.behind);
            if ahead == 0 && behind == 0 {
                cformat!(
                    "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} is up to date with upstream\n"
                )
            } else if ahead > 0 && behind > 0 {
                cformat!(
                    "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has diverged (⇡{ahead} ⇣{behind}) but no unique file changes\n"
                )
            } else if ahead > 0 {
                cformat!(
                    "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has no unpushed file changes\n"
                )
            } else {
                cformat!(
                    "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} is behind upstream (⇣{behind}) but no file changes\n"
                )
            }
        };

        if let Some(cached) =
            preview_cache::read_upstream_diff(repo, item.head(), upstream_sha, width)
        {
            return render(&cached);
        }

        let probe_range = format!("{}...{upstream_sha}", item.head());
        let Ok(counts) = repo.run_command(&[
            "rev-list",
            "--left-right",
            "--count",
            "--end-of-options",
            &probe_range,
        ]) else {
            return cformat!(
                "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has no upstream tracking branch\n"
            );
        };
        let mut parts = counts.split_whitespace();
        let parsed = parts
            .next()
            .zip(parts.next())
            .and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)));
        let Some((ahead, behind)) = parsed else {
            // Unreachable if `rev-list --left-right --count` succeeded —
            // git guarantees two whitespace-separated integers. Fall
            // through to the safe no-upstream message rather than
            // fabricating zeros if git ever changes output format.
            return cformat!(
                "{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has no upstream tracking branch\n"
            );
        };

        let body = if ahead == 0 && behind == 0 {
            None
        } else {
            // Ahead or diverged shows this branch's unique changes
            // (upstream…head); behind-only shows what upstream has
            // (head…upstream).
            let (base, head) = if ahead > 0 {
                (upstream_sha, item.head())
            } else {
                (item.head(), upstream_sha)
            };
            let body = repo.merge_base(base, head).and_then(|merge_base| {
                let Some(merge_base) = merge_base else {
                    anyhow::bail!("{base} and {head} have no merge base");
                };
                repo.prepare_diff(merge_base, head)
                    .capture_stat_and_patch(width)
            });
            match body {
                Ok(body) => body,
                Err(error) => {
                    log::debug!("Could not compute upstream diff for {branch}: {error:#}");
                    return Self::unavailable_diff(branch, "upstream diff");
                }
            }
        };

        let entry = preview_cache::UpstreamDiffCacheEntry {
            ahead,
            behind,
            body,
        };
        preview_cache::write_upstream_diff(repo, item.head(), upstream_sha, width, &entry);
        render(&entry)
    }

    /// Compute log preview for a worktree item.
    ///
    /// Splits work into a SHA-deterministic part that's safe to disk-cache
    /// (raw `git log --graph` output and the per-commit insertions/deletions
    /// map from `batch_fetch_stats`) and a path that has to recompute on
    /// every call (merge-base + rev-list for the dim/bright split, plus
    /// `format_log_output` for relative timestamps). This keeps the cache
    /// key out of `main`'s SHA — a `git fetch` advancing `origin/main`
    /// doesn't invalidate any entry — while preserving correctness as
    /// `main` and wall-clock advance.
    ///
    /// Returns the rendered preview and a flag for whether the disk cache
    /// was hit. The orchestrator uses the flag to schedule a background
    /// refresh — see [`Self::refresh_log_preview`] and the `LogCacheEntry`
    /// docstring for why decorations baked into `raw_log` need refreshing
    /// even though the cache key is correct.
    pub(super) fn compute_log_preview(
        repo: &Repository,
        item: &ListItem,
        width: usize,
        height: usize,
    ) -> (String, bool) {
        Self::compute_log_preview_inner(repo, item.head(), item.branch_name(), width, height, false)
    }

    /// Force-recompute the Log preview, bypassing the disk-cache read but
    /// writing through. Returns the freshly rendered string. Called by the
    /// orchestrator's refresh worker after a cache hit so the next visit
    /// sees decorations that match current ref topology.
    pub(super) fn refresh_log_preview(
        repo: &Repository,
        item: &ListItem,
        width: usize,
        height: usize,
    ) -> String {
        Self::compute_log_preview_inner(repo, item.head(), item.branch_name(), width, height, true)
            .0
    }

    /// Render the rich local `git log` for an arbitrary `(head, branch)` pair —
    /// the same graph + dim/bright merge-base split + timestamps the worktree
    /// rows show. Used by the `--prs` `log` tab for a row whose head commit is
    /// already in the local object store (a same-repo PR off a fetched
    /// `origin`); see `prs::compute_pr_log`. Discards the disk-hit flag — a
    /// `--prs` row's preview renders once with no background-refresh loop, so
    /// there's nothing to reschedule.
    pub(super) fn compute_log_for_head(
        repo: &Repository,
        head: &str,
        branch: &str,
        width: usize,
        height: usize,
    ) -> String {
        Self::compute_log_preview_inner(repo, head, branch, width, height, false).0
    }

    fn compute_log_preview_inner(
        repo: &Repository,
        head: &str,
        branch: &str,
        width: usize,
        height: usize,
        force_recompute: bool,
    ) -> (String, bool) {
        // Minimum preview width to show timestamps (adds ~7 chars: space + 4-char time + space)
        // Note: preview is typically 50% of terminal width, so 50 = 100-col terminal
        const TIMESTAMP_WIDTH_THRESHOLD: usize = 50;
        // Tab header takes 3 lines (tabs + controls + blank)
        const HEADER_LINES: usize = 3;

        let show_timestamps = width >= TIMESTAMP_WIDTH_THRESHOLD;
        // Calculate how many log lines fit in preview (height minus header)
        let log_limit = height.saturating_sub(HEADER_LINES).max(1);
        let reset = Reset;

        // The dim/bright split uses the same base as the committed tab: the
        // default branch, or its upstream when the local ref lags it. That
        // tab's memoized base (`Repository::branch_diff_spec`) holds the SHA
        // from when the picker started, so read the refs here on every call
        // to track the base's current position. See the cache entry docstring
        // for why the split stays off the SHA-keyed disk cache.
        //
        // Error handling note: this code runs in an interactive preview
        // pane. Silent fallbacks beat disruptive errors during navigation;
        // the preview is supplementary, users can still select worktrees
        // even if a probe fails.
        let default_branch = repo.default_branch();
        let refs = default_branch
            .as_deref()
            .and_then(|name| repo.capture_branch_refs(&[name]).ok());
        let targets = refs
            .as_ref()
            .and_then(|refs| repo.integration_targets(refs));
        let Some(merge_base) = select_comparison_base(targets.as_ref(), default_branch.as_deref())
            .and_then(|base| repo.resolve_through(refs.as_ref(), base).ok())
            .and_then(|base_sha| repo.merge_base(&base_sha, head).ok())
        else {
            return (
                cformat!("{INFO_SYMBOL}{reset} <bold>{branch}</>{reset} has no commits\n"),
                false,
            );
        };
        let is_default_branch = default_branch.as_deref() == Some(branch);
        let log_limit_str = log_limit.to_string();

        // Get commits after merge-base (for dimming logic)
        // These are commits reachable from HEAD but not from merge-base, shown bright.
        // Commits before merge-base (shared with the base) are shown dimmed.
        // Bounded to log_limit since we only need to check displayed commits.
        let unique_commits: Option<HashSet<String>> = if is_default_branch {
            // On default branch: no dimming (None means show everything bright)
            None
        } else if let Some(merge_base) = merge_base {
            // On feature branch: get commits unique to this branch
            // rev-list A...B --right-only gives commits reachable from B but not A
            let range = format!("{}...{}", merge_base, head);
            let commits = repo
                .run_command(&["rev-list", &range, "--right-only", "-n", &log_limit_str])
                .map(|out| out.lines().map(String::from).collect())
                .unwrap_or_default();
            Some(commits) // Some(empty) means dim everything
        } else {
            // Orphan branch: no common ancestor, so every commit is its own
            None
        };

        // Cacheable: the raw `git log --graph` output plus per-commit
        // stats. Both are pure functions of (head, width, height); on a
        // disk-cache hit we skip the `git log` and `git diff-tree` calls
        // entirely. On miss we compute and write through. `force_recompute`
        // bypasses the read (the refresh path) but always writes.
        let cached = if force_recompute {
            None
        } else {
            preview_cache::read_log(repo, head, width, height)
        };
        let was_disk_hit = cached.is_some();
        // On `git log` failure (effectively unreachable — merge-base
        // already validated `head`), `unwrap_or_default()` yields an
        // empty entry which `process_log_with_dimming` + `format_log_output`
        // render as empty output below. We deliberately skip the disk
        // write in that case: persisting an empty `LogCacheEntry` would
        // poison the SHA-keyed cache so a single transient failure
        // suppresses the preview indefinitely.
        let entry = cached.unwrap_or_else(|| {
            let fresh = Self::compute_log_raw_and_stats(repo, head, log_limit, show_timestamps);
            if let Some(ref f) = fresh {
                preview_cache::write_log(repo, head, width, height, f);
            }
            fresh.unwrap_or_default()
        });

        let (processed, _hashes) =
            process_log_with_dimming(&entry.raw_log, unique_commits.as_ref());
        let rendered = if show_timestamps {
            // `format_log_output` reads `epoch_now()` so relative-time
            // strings ("5m" / "2h" / "3d") track wall-clock on every call,
            // even when serving from cache.
            format_log_output(&processed, &entry.stats)
        } else {
            // Strip hash markers (SOH...NUL) since we're not using format_log_output
            strip_hash_markers(&processed)
        };
        (rendered, was_disk_hit)
    }

    /// Run `git log --graph` and (when timestamps are shown) `batch_fetch_stats`,
    /// returning the SHA-deterministic payload to store in the disk cache.
    /// Returns `None` only when `git log` itself fails — caller renders an
    /// empty preview in that case.
    fn compute_log_raw_and_stats(
        repo: &Repository,
        head: &str,
        log_limit: usize,
        show_timestamps: bool,
    ) -> Option<preview_cache::LogCacheEntry> {
        // Format strings for git log
        // Without timestamps: hash (colored/dimmed), then message
        // Format includes full hash (for matching) between SOH and NUL delimiters.
        // Display content uses \x1f to separate fields for timestamp parsing.
        // Format: SOH full_hash NUL short_hash \x1f timestamp \x1f decorations+message
        // Using delimiters allows parsing without assuming fixed hash length (SHA-256 safe)
        // Note: Use %x01/%x00 (git's hex escapes) to avoid embedding control chars in argv
        let timestamp_format = format!(
            "--format=%x01%H%x00%C(auto)%h{}%ct{}%C(auto)%d%C(reset) %s",
            FIELD_DELIM, FIELD_DELIM
        );
        let no_timestamp_format = "--format=%x01%H%x00%C(auto)%h%C(auto)%d%C(reset) %s";
        let format: &str = if show_timestamps {
            &timestamp_format
        } else {
            no_timestamp_format
        };
        let log_limit_str = log_limit.to_string();
        let args = vec![
            "log",
            "--graph",
            "--no-show-signature",
            format,
            "--color=always",
            "-n",
            &log_limit_str,
            head,
        ];

        let raw_log = repo.run_command(&args).ok()?;

        let stats = if show_timestamps {
            // Pull hashes from the raw log via `process_log_with_dimming`
            // with `unique_commits = None` — that path doesn't apply any
            // dim styling, so we get a clean hash list for the stats fetch
            // without baking dimming into the cached value.
            let (_processed, hashes) = process_log_with_dimming(&raw_log, None);
            batch_fetch_stats(repo, &hashes)
        } else {
            std::collections::HashMap::new()
        };

        Some(preview_cache::LogCacheEntry { raw_log, stats })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::list::model::WorktreeData;
    use ansi_str::AnsiStr;
    use insta::assert_snapshot;

    fn as_worktree(item: ListItem, path: &std::path::Path, data: WorktreeData) -> ListItem {
        let subject = worktrunk::git::WorktreeRef::new(path, item.branch(), item.head());
        ListItem::new_worktree(subject, data)
    }

    /// Text after an `\x1b[0m` reset inherits the row's line-level foreground.
    /// A branch-only row opens with a dim `/ ` gutter closed by `\x1b[0m`, so
    /// its (non-removable) branch name used to parse to an explicit
    /// `fg = Reset` — the terminal's default foreground, which overrides skim's
    /// selected-row `current:237` and is light-on-light on a dark theme.
    #[test]
    fn ansi_to_line_leaves_reset_foreground_to_the_row_style() {
        let line = ansi_to_line("\x1b[2m/ \x1b[0mfeature \x1b[33m✗\x1b[39m");
        let fgs: Vec<_> = line
            .spans
            .iter()
            .map(|span| (span.content.as_ref(), span.style.fg))
            .collect();
        assert_eq!(
            fgs,
            vec![("/ ", None), ("feature ", None), ("✗", Some(Color::Yellow))]
        );
        assert!(line.spans.iter().all(|span| span.style.bg.is_none()));
    }

    #[test]
    fn ansi_to_line_strips_colors_when_colorless() {
        let line = ansi_to_line_with("\x1b[1;31mbold\x1b[0m \x1b[4;38;5;240munder\x1b[0m", true);
        assert!(line.spans.iter().all(|span| span.style.fg.is_none()));
        assert!(line.spans.iter().all(|span| span.style.bg.is_none()));
        assert!(
            line.spans
                .iter()
                .all(|span| span.style.underline_color.is_none())
        );
        assert!(line.spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert!(
            line.spans[2]
                .style
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
    }

    #[test]
    fn strip_sgr_colors_keeps_non_color_styles_and_handles_extended_forms() {
        let styled = concat!(
            "\x1b[1;31ma\x1b[39;22m ",
            "\x1b[38;5;240;4mb\x1b[24;48;2;1;2;3m ",
            "\x1b[38:2::10:20:30;2mc\x1b[m\x1b[92md",
            "\x1b[2K\x1b[38;9;1me\x1b[0m",
        );
        assert_eq!(
            strip_sgr_colors(styled),
            "\x1b[1ma\x1b[22m \x1b[4mb\x1b[24m \x1b[2mc\x1b[md\x1b[2K\x1b[1me\x1b[0m"
        );
        assert_eq!(strip_sgr_colors("plain"), "plain");
        assert_eq!(strip_sgr_colors("tail\x1b[31"), "tail\x1b[31");
        assert_eq!(strip_sgr_colors("\x1b[31─ok"), "\x1b[31─ok");
    }

    /// `anchor_faint_under_selection` recolors faint text to an explicit gray
    /// only on the selected row (and only foreground-less faint spans), so the
    /// "safe to delete" gray survives skim's selection highlight while
    /// off-cursor rows keep their `DIM` styling.
    #[test]
    fn anchor_faint_under_selection_targets_only_the_selected_row() {
        use ratatui::style::Style;

        // A removable row's branch (faint, no fg), a faint span whose fg parsed
        // to an explicit `Reset` (e.g. `\x1b[2m\x1b[39m`), a colored diff count
        // (faint but explicitly green), and a plain span.
        let make = || {
            Line::from(vec![
                Span::styled(
                    "safe-to-delete",
                    Style::default().add_modifier(Modifier::DIM),
                ),
                Span::styled(
                    "path",
                    Style::default()
                        .fg(Color::Reset)
                        .add_modifier(Modifier::DIM),
                ),
                Span::styled(
                    "+1",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::DIM),
                ),
                Span::raw("main"),
            ])
        };

        // Off-cursor rows (base_style fg unset / Reset) are left untouched.
        for fg in [None, Some(Color::Reset)] {
            let ctx = DisplayContext {
                base_style: Style {
                    fg,
                    ..Style::default()
                },
                ..Default::default()
            };
            let out = anchor_faint_under_selection(make(), &ctx);
            assert!(out.spans[0].style.add_modifier.contains(Modifier::DIM));
            assert_eq!(out.spans[0].style.fg, None);
            assert!(out.spans[1].style.add_modifier.contains(Modifier::DIM));
        }

        // The selected row (base_style carries a concrete `current` fg) re-anchors
        // both the fg-unset and the `Reset`-fg faint spans to gray and drops their
        // DIM; the green span keeps its color, and the plain span is unchanged.
        let selected = DisplayContext {
            base_style: Style::default().fg(Color::Indexed(237)),
            ..Default::default()
        };
        let out = anchor_faint_under_selection(make(), &selected);
        for i in [0, 1] {
            assert_eq!(out.spans[i].style.fg, Some(SELECTED_FAINT_FG));
            assert!(!out.spans[i].style.add_modifier.contains(Modifier::DIM));
        }
        assert_eq!(out.spans[2].style.fg, Some(Color::Green));
        assert!(out.spans[2].style.add_modifier.contains(Modifier::DIM));
        assert_eq!(out.spans[3].style.fg, None);
    }

    /// A minimal `LocalCheckout` for row construction in tests: a branch-only
    /// snapshot item, a demand channel with no worker behind it (requests
    /// recorded, never served), and defaulted local signals (no upstream, no
    /// summaries, unknown diff content).
    fn test_local_checkout(branch: &str) -> LocalCheckout {
        LocalCheckout {
            item: Arc::new(ListItem::new_branch(
                "0000000".to_string(),
                branch.to_string(),
            )),
            demand: PreviewDemand::new(),
            spawn_gen: SpawnGeneration::default(),
            has_upstream: false,
            summaries_enabled: false,
            local_content: Arc::new(Mutex::new(LocalContent::default())),
            morphed: Arc::new(AtomicBool::new(false)),
        }
    }

    fn test_local_row_id(branch: &str) -> PickerRowId {
        PickerRowId::local(&test_local_checkout(branch).item)
    }

    /// Build a worktree-backed [`PickerRow`] for tests, with the
    /// given branch, preview cache, and live `pr_status` slot value; the local
    /// signals default (no upstream, no summaries, unknown diff content).
    fn worktree_test_row(
        branch: &str,
        preview_cache: PreviewCache,
        pr_status: Option<Option<PrStatus>>,
    ) -> PickerRow {
        let local = test_local_checkout(branch);
        PickerRow {
            search_base: String::new(),
            gutter: '@',
            rendered: Arc::new(Mutex::new(String::new())),
            branch_name: branch.to_string(),
            output_token: branch.to_string(),
            subject: PickerRowSubject::Local(local),
            preview_cache,
            pr_status: Arc::new(Mutex::new(pr_status)),
            notifier: PreviewNotifier::detached(),
        }
    }

    /// Width at which all eight full-form tabs fit, so the snapshots capture the
    /// full bar (the compact fallback has its own test).
    const WIDE: usize = 200;

    #[test]
    fn listed_pr_log_survives_a_width_change() {
        // A `--prs` row fetches its `log` once, at the startup width. After a
        // resize the pane renders at another width and must still find that
        // fetch rather than fall back to a loading placeholder nothing refills.
        let cache: PreviewCache = Arc::new(DashMap::new());
        let pr_ref = PrRef::pr(42);
        let row = PickerRow {
            search_base: String::new(),
            gutter: '#',
            rendered: Arc::new(Mutex::new(String::new())),
            branch_name: "feature".to_string(),
            output_token: "pr:42".to_string(),
            subject: PickerRowSubject::ChangeRequest(pr_ref),
            preview_cache: Arc::clone(&cache),
            pr_status: Arc::new(Mutex::new(None)),
            notifier: PreviewNotifier::detached(),
        };
        cache.insert(
            preview_cache_key(row.preview_key(), PreviewMode::Log, 58),
            "abc12345  Fix it\n".to_string(),
        );

        let pane = row.render_preview(PreviewMode::Log, 99, 24);
        assert!(pane.ends_with("abc12345  Fix it\n"), "pane: {pane:?}");
    }

    /// A worktree row whose diff tabs all have content — every diff signal known
    /// and non-empty.
    const CONTENT_FULL: LocalContent = LocalContent {
        working_tree: Some(true),
        summary_working_tree: Some(true),
        branch_diff: Some(true),
        upstream_diverged: Some(true),
    };

    /// A worktree row whose diff tabs are all *known* empty — a clean
    /// working tree, no commits ahead, and up to date with a present upstream.
    const CONTENT_EMPTY: LocalContent = LocalContent {
        working_tree: Some(false),
        summary_working_tree: Some(false),
        branch_diff: Some(false),
        upstream_diverged: Some(false),
    };

    #[test]
    fn test_render_preview_tabs() {
        // Each mode active, on a worktree row whose diffs all have content
        // (uncommitted changes, commits ahead, diverged from upstream) with
        // summaries enabled but no PR (tabs 1-6 available; tabs 7 pr and 8
        // comments dim). The active tab is bold + underlined, inactive available
        // tabs plain, and on the `pr` iteration tab 7 is active-but-empty —
        // exercising the rule that emptiness dims even the active tab, which
        // then carries the underline alone. Verifies labels and structure.
        let wt = TabAvailability::worktree(CONTENT_FULL, true, true, false);
        for (name, mode) in [
            ("unified_diff", PreviewMode::UnifiedDiff),
            ("working_tree", PreviewMode::WorkingTree),
            ("branch_diff", PreviewMode::BranchDiff),
            ("log", PreviewMode::Log),
            ("upstream_diff", PreviewMode::UpstreamDiff),
            ("summary", PreviewMode::Summary),
            ("pr", PreviewMode::Pr),
        ] {
            assert_snapshot!(name, render_preview_tabs(mode, wt, WIDE));
        }

        // Empty states. Three rows:
        // - `empty_upstream_and_summary`: diffs still loading (so tabs 1–3
        //   read as available), no upstream ref, summaries disabled, no PR — dims
        //   tabs 5, 6, 7, and 8.
        // - `empty_all_local_diffs`: every diff *known* empty (clean working tree,
        //   no commits ahead, up to date with a present upstream) — dims tabs 1,
        //   2, 3, 5, plus 6/7/8, leaving only `log`. This is the behavior the diff
        //   tabs gained: a dimmed tab once the diff is known empty.
        // - `pr_row`: a listed-PR row dims the complete/working/committed/
        //   upstream/summary tabs but keeps log/pr/comments.
        assert_snapshot!(
            "empty_upstream_and_summary",
            render_preview_tabs(
                PreviewMode::WorkingTree,
                TabAvailability::worktree(LocalContent::default(), false, false, false),
                WIDE,
            )
        );
        assert_snapshot!(
            "empty_all_local_diffs",
            render_preview_tabs(
                PreviewMode::WorkingTree,
                TabAvailability::worktree(CONTENT_EMPTY, true, false, false),
                WIDE,
            )
        );
        assert_snapshot!(
            "pr_row",
            render_preview_tabs(PreviewMode::Pr, TabAvailability::listed_pr(), WIDE)
        );
    }

    #[test]
    fn tab_cycles_only_through_tabs_with_content() {
        let listed_pr = TabAvailability::listed_pr();
        assert_eq!(
            listed_pr.cycle_from(PreviewMode::Pr, true),
            PreviewMode::Comments
        );
        assert_eq!(
            listed_pr.cycle_from(PreviewMode::Pr, false),
            PreviewMode::Log,
            "shift-tab skips every empty local tab"
        );

        let clean_local = TabAvailability::worktree(CONTENT_EMPTY, true, false, false);
        assert_eq!(
            clean_local.cycle_from(PreviewMode::UnifiedDiff, true),
            PreviewMode::Log,
            "a clean row advances to its only available tab"
        );
        assert_eq!(
            clean_local.cycle_from(PreviewMode::Log, true),
            PreviewMode::Log,
            "cycling a one-tab row stays on that tab"
        );

        let changed_local = TabAvailability::worktree(CONTENT_FULL, true, true, false);
        assert_eq!(
            changed_local.cycle_from(PreviewMode::Summary, true),
            PreviewMode::UnifiedDiff,
            "cycling wraps past empty PR-backed tabs"
        );
    }

    /// `LocalContent::from_item` reads each diff tab's emptiness off the row's
    /// `ListItem`, matching exactly what the corresponding pane renders.
    #[test]
    fn local_content_mirrors_item_diff_state() {
        use crate::commands::list::model::{UpstreamStatus, WorkingTreeStatus, WorktreeData};

        // A branch-only row has no working tree, so its working-tree tab is empty
        // immediately (no loading window). The other signals are still unknown.
        let branch = ListItem::new_branch("abc".into(), "feature".into());
        let c = LocalContent::from_item(&branch);
        assert_eq!(c.working_tree, Some(false), "branch-only: no working tree");
        assert_eq!(c.branch_diff, None, "branch_diff loads from item.counts");
        assert_eq!(
            c.upstream_diverged, None,
            "upstream loads from item.upstream"
        );

        // `branch_diff` follows the commits-ahead count vs the local default (the
        // pane's base), not `has_file_changes` (integration target).
        use crate::commands::list::model::AheadBehind;
        let mut ahead = ListItem::new_branch("abc".into(), "feature".into());
        ahead.counts = Some(AheadBehind {
            ahead: 2,
            behind: 0,
        });
        assert_eq!(LocalContent::from_item(&ahead).branch_diff, Some(true));
        ahead.counts = Some(AheadBehind {
            ahead: 0,
            behind: 3,
        });
        assert_eq!(
            LocalContent::from_item(&ahead).branch_diff,
            Some(false),
            "behind-only (no commits ahead) is empty"
        );
        // An orphan has an ill-defined three-dot diff — stays available even with
        // a zero ahead count.
        ahead.is_orphan = Some(true);
        assert_eq!(
            LocalContent::from_item(&ahead).branch_diff,
            Some(true),
            "orphan keeps branch_diff available"
        );

        // `upstream_diverged` is true only when a *present* upstream is ahead or
        // behind; a configured-but-even upstream, and no remote at all, are empty.
        let with_upstream = |remote: Option<&str>, a: usize, b: usize| {
            let mut item = ListItem::new_branch("abc".into(), "feature".into());
            item.upstream = Some(UpstreamStatus {
                remote: remote.map(String::from),
                ahead: a,
                behind: b,
                ..Default::default()
            });
            LocalContent::from_item(&item).upstream_diverged
        };
        assert_eq!(with_upstream(Some("origin/feature"), 2, 0), Some(true));
        assert_eq!(with_upstream(Some("origin/feature"), 0, 3), Some(true));
        assert_eq!(
            with_upstream(Some("origin/feature"), 0, 0),
            Some(false),
            "up to date with a present upstream is empty"
        );
        assert_eq!(
            with_upstream(None, 0, 0),
            Some(false),
            "no remote configured is empty"
        );

        // `working_tree` matches the temporary-index diff: tracked and untracked
        // changes both count.
        let worktree_with = |status: WorkingTreeStatus| {
            let item = as_worktree(
                ListItem::new_branch("abc".into(), "feature".into()),
                std::path::Path::new("/tmp/feature"),
                WorktreeData {
                    working_tree_status: Some(status),
                    ..Default::default()
                },
            );
            LocalContent::from_item(&item).working_tree
        };
        // staged, modified, renamed, deleted → tracked content present.
        assert_eq!(
            worktree_with(WorkingTreeStatus::new(false, true, false, false, false)),
            Some(true),
            "modified is tracked content"
        );
        // untracked only is content too: the preview registers it with
        // intent-to-add in a temporary index.
        assert_eq!(
            worktree_with(WorkingTreeStatus::new(false, false, true, false, false)),
            Some(true),
            "untracked alone is shown by the working-tree diff"
        );
        // A worktree whose status task hasn't landed yet stays loading.
        let pending = as_worktree(
            ListItem::new_branch("abc".into(), "feature".into()),
            std::path::Path::new("/tmp/feature"),
            WorktreeData::default(),
        );
        assert_eq!(LocalContent::from_item(&pending).working_tree, None);
    }

    /// The diff tabs stay available while their signal is still loading, dim once
    /// it's known empty, and `upstream` additionally requires the synchronous
    /// `has_upstream` floor — a branch with no tracking ref dims immediately, even
    /// before (or despite) the live ahead/behind signal.
    #[test]
    fn diff_tabs_dim_only_once_known_empty() {
        let has = |avail: TabAvailability| {
            (
                avail.contains(PreviewMode::UnifiedDiff),
                avail.contains(PreviewMode::WorkingTree),
                avail.contains(PreviewMode::BranchDiff),
                avail.contains(PreviewMode::UpstreamDiff),
            )
        };

        // Loading (default): every diff tab available — we don't dim before we know.
        assert_eq!(
            has(TabAvailability::worktree(
                LocalContent::default(),
                true,
                false,
                false
            )),
            (true, true, true, true),
            "loading → available"
        );

        // Known empty + a present upstream: all three dim.
        assert_eq!(
            has(TabAvailability::worktree(CONTENT_EMPTY, true, false, false)),
            (false, false, false, false),
            "known empty → dim"
        );

        // Known non-empty: all three available.
        assert_eq!(
            has(TabAvailability::worktree(CONTENT_FULL, true, false, false)),
            (true, true, true, true),
            "known content → available"
        );

        // No tracking ref: the upstream tab dims regardless of the live signal —
        // the synchronous floor wins over a (stale or loading) divergence read.
        assert!(
            !has(TabAvailability::worktree(CONTENT_FULL, false, false, false)).3,
            "no upstream ref → dim despite a 'diverged' signal"
        );
    }

    /// The summary tab needs both the process-wide `[commit.generation]` flag and
    /// something to summarize — its content is the combined diff (`branch_diff` or
    /// `working_tree`), so it dims in lockstep with the "no changes to summarize"
    /// pane rather than only when summaries are disabled. Like the diff tabs, it
    /// stays available while either signal is still loading.
    #[test]
    fn summary_tab_tracks_combined_diff_content() {
        let summary = |content, summaries_enabled| {
            TabAvailability::worktree(content, true, summaries_enabled, false)
                .contains(PreviewMode::Summary)
        };

        // Summaries disabled dims the tab regardless of content.
        assert!(!summary(CONTENT_FULL, false), "disabled → dim");

        // Enabled + content in either diff → available.
        assert!(summary(CONTENT_FULL, true), "enabled + content → available");

        // Enabled but both diffs *known* empty (clean tree, no commits ahead) →
        // dim, matching the "has no changes to summarize" pane. This is the bug
        // the gate fixes: previously the tab stayed solid here.
        assert!(
            !summary(CONTENT_EMPTY, true),
            "enabled + nothing to summarize → dim"
        );

        // Only one diff has content → still something to summarize → available.
        let working_only = LocalContent {
            working_tree: Some(true),
            summary_working_tree: Some(true),
            branch_diff: Some(false),
            upstream_diverged: Some(false),
        };
        let branch_only = LocalContent {
            working_tree: Some(false),
            summary_working_tree: Some(false),
            branch_diff: Some(true),
            upstream_diverged: Some(false),
        };
        assert!(
            summary(working_only, true),
            "uncommitted changes → available"
        );
        assert!(summary(branch_only, true), "commits ahead → available");

        let untracked_only = LocalContent {
            working_tree: Some(true),
            summary_working_tree: Some(false),
            branch_diff: Some(false),
            upstream_diverged: Some(false),
        };
        assert!(
            !summary(untracked_only, true),
            "untracked-only work is absent from the summary pane's combined diff"
        );

        // Still loading (both unknown) → available; don't dim before we know.
        assert!(
            summary(LocalContent::default(), true),
            "loading → available"
        );
    }

    /// Narrow panes can't fit the full bar (skim renders previews with wrapping
    /// off, so it would truncate the `pr` / `comments` tabs — exactly the ones
    /// with content on a `--prs` row). The compact fallback keeps every
    /// accelerator digit visible and labels only the active tab.
    #[test]
    fn render_preview_tabs_compacts_when_narrow() {
        // A --prs row with the `pr` tab active, in a narrow pane.
        let compact = render_preview_tabs(PreviewMode::Pr, TabAvailability::listed_pr(), 40);
        let plain = compact.lines().next().unwrap().ansi_strip().to_string();
        // Every digit 1-8 is present; only the active tab keeps its label.
        for n in 1..=8 {
            assert!(
                plain.contains(&n.to_string()),
                "digit {n} present: {plain:?}"
            );
        }
        assert!(plain.contains("7: pr"), "active tab labeled: {plain:?}");
        assert!(
            !plain.contains("comments"),
            "inactive label dropped: {plain:?}"
        );
        assert!(
            !plain.contains("committed"),
            "inactive label dropped: {plain:?}"
        );
        // The compact bar fits a narrow pane where the full bar would not.
        assert!(visual_width(&plain) <= 40, "fits the pane: {plain:?}");

        // The same row in a wide pane uses the full bar (labels for all tabs).
        let full = render_preview_tabs(PreviewMode::Pr, TabAvailability::listed_pr(), WIDE);
        assert!(
            full.contains("8: ") && full.contains("comments"),
            "wide pane keeps full labels"
        );

        // Boundary: the switch is `visual_width(full) <= width`. Measure the full
        // bar's own width, then check that exactly that width stays full while one
        // column narrower compacts (the `pr` tab is active, so only the full bar
        // carries the inactive `comments` label).
        let avail = TabAvailability::listed_pr();
        let full_w = visual_width(full.lines().next().unwrap());
        let at_fit = render_preview_tabs(PreviewMode::Pr, avail, full_w);
        assert!(
            at_fit.contains("comments"),
            "full bar at exact-fit width: {at_fit:?}"
        );
        let one_under = render_preview_tabs(PreviewMode::Pr, avail, full_w - 1);
        assert!(
            !one_under.contains("comments"),
            "compacts one column under: {one_under:?}"
        );
    }

    #[test]
    fn header_loading_marker_shows_until_cleared() {
        // `--prs` mode: the header carries a dim "loading…" marker while the
        // forge call is in flight, dropped once the `--prs` thread clears the
        // shared flag.
        let pending = Arc::new(AtomicBool::new(true));
        let header = HeaderSkimItem {
            display_text: "Branch  CI".to_string(),
            display_text_with_ansi: "Branch  CI".to_string(),
            loading: Some(HeaderLoading {
                pending: Arc::clone(&pending),
                marker_ansi: "↳ Loading open PRs…".to_string(),
            }),
            flash: Arc::new(HeaderFlash::default()),
        };
        let text = |h: &HeaderSkimItem| {
            h.display(DisplayContext::default())
                .spans
                .iter()
                .map(|s| s.content.as_ref().to_string())
                .collect::<String>()
        };

        assert!(
            text(&header).contains("Loading open PRs"),
            "marker shows while pending"
        );

        pending.store(false, Ordering::Relaxed);
        let cleared = text(&header);
        assert!(
            !cleared.contains("Loading"),
            "marker gone once cleared: {cleared:?}"
        );
        assert!(
            cleared.contains("Branch"),
            "column header remains: {cleared:?}"
        );
    }

    #[test]
    fn header_flash_takes_the_slot_then_clears() {
        // A declined-`alt-x` flash shows in place of the column labels (and over
        // an in-flight loading marker), then yields back once cleared.
        let pending = Arc::new(AtomicBool::new(true));
        let flash = Arc::new(HeaderFlash::default());
        let header = HeaderSkimItem {
            display_text: "Branch  CI".to_string(),
            display_text_with_ansi: "Branch  CI".to_string(),
            loading: Some(HeaderLoading {
                pending: Arc::clone(&pending),
                marker_ansi: "↳ Loading open PRs…".to_string(),
            }),
            flash: Arc::clone(&flash),
        };
        let text = |h: &HeaderSkimItem| {
            h.display(DisplayContext::default())
                .spans
                .iter()
                .map(|s| s.content.as_ref().to_string())
                .collect::<String>()
        };

        // No flash yet → the loading marker holds the slot.
        assert!(text(&header).contains("Loading open PRs"));

        // The flash takes priority even over an in-flight loading marker.
        let generation = flash.set("Can't remove the current worktree".to_string());
        let shown = text(&header);
        assert!(
            shown.contains("Can't remove the current worktree"),
            "flash takes the slot over the loading marker: {shown:?}"
        );
        assert!(
            !shown.contains("Loading"),
            "flash hides the marker: {shown:?}"
        );

        // A newer flash bumps the generation, so the first flash's clear is a
        // no-op — the second message stays put.
        flash.set("Kept feature — branch is unmerged".to_string());
        flash.clear_if_current(generation);
        let still = text(&header);
        assert!(
            still.contains("Kept feature — branch is unmerged"),
            "stale clear can't wipe a newer flash: {still:?}"
        );

        // Clearing at the current generation yields the slot back — here to the
        // still-pending loading marker.
        let latest = flash.set("Kept feature — branch is unmerged".to_string());
        flash.clear_if_current(latest);
        assert!(
            text(&header).contains("Loading open PRs"),
            "the loading marker returns once the flash clears while still pending"
        );

        // With nothing else claiming the slot, the column labels return.
        pending.store(false, Ordering::Relaxed);
        assert!(
            text(&header).contains("Branch"),
            "the column labels return once flash and loading are both clear"
        );
    }

    #[test]
    fn test_loading_placeholder_all_modes() {
        // Verifies wording and refresh-key hint per mode.
        for (name, mode) in [
            ("unified_diff", PreviewMode::UnifiedDiff),
            ("working_tree", PreviewMode::WorkingTree),
            ("branch_diff", PreviewMode::BranchDiff),
            ("log", PreviewMode::Log),
            ("upstream_diff", PreviewMode::UpstreamDiff),
            ("summary", PreviewMode::Summary),
            // `Pr` isn't backed by the preview cache — it renders from the
            // row's live `pr_status` slot via `render_pr_pane`, so the
            // `loading_placeholder` path never covers it.
        ] {
            assert_snapshot!(
                format!("loading_placeholder_{name}"),
                PickerRow::loading_placeholder(mode)
            );
        }
    }

    #[test]
    fn test_preview_for_mode_summary_cache() {
        // Cache hit returns cached content; cache miss computes the placeholder
        let cache_hit = {
            let preview_cache: PreviewCache = Arc::new(DashMap::new());
            preview_cache.insert(
                preview_cache_key(test_local_row_id("feature"), PreviewMode::Summary, 80),
                "Add auth module\n\nImplements JWT-based authentication.".to_string(),
            );
            worktree_test_row("feature", preview_cache, None)
        };

        let cache_miss = worktree_test_row("feature", Arc::new(DashMap::new()), None);

        assert_snapshot!(
            "cache_hit",
            cache_hit.preview_for_mode(PreviewMode::Summary, 80, 40)
        );
        assert_snapshot!(
            "cache_miss",
            cache_miss.preview_for_mode(PreviewMode::Summary, 80, 40)
        );
    }

    #[test]
    fn row_url_resolve() {
        use crate::commands::list::ci_status::{CiSource, CiStatus, PrRef, ReviewState};

        // Static URL (a `--prs` row): resolves directly.
        assert_eq!(
            RowUrl::Static(Some("https://x/pull/1".into()))
                .resolve()
                .as_deref(),
            Some("https://x/pull/1")
        );
        assert_eq!(RowUrl::Static(None).resolve(), None);

        // Live slot (a worktree row): `None` (still fetching) and `Some(None)`
        // (no PR) both resolve to no URL — alt-o is a no-op until a PR lands.
        let loading: PrStatusSlot = Arc::new(Mutex::new(None));
        assert_eq!(RowUrl::Live(loading).resolve(), None);
        let no_pr: PrStatusSlot = Arc::new(Mutex::new(Some(None)));
        assert_eq!(RowUrl::Live(no_pr).resolve(), None);

        // A live status carrying a URL resolves to it.
        let status = PrStatus {
            ci_status: CiStatus::Passed,
            source: CiSource::PullRequest,
            is_stale: false,
            is_priming: false,
            url: Some("https://x/pull/2".into()),
            number: Some(PrRef::pr(2)),
            review_state: Some(ReviewState::Approved),
            title: None,
            body: None,
            author: None,
            comment_count: None,
            updated_at: None,
        };
        let with_url: PrStatusSlot = Arc::new(Mutex::new(Some(Some(status))));
        assert_eq!(
            RowUrl::Live(with_url).resolve().as_deref(),
            Some("https://x/pull/2")
        );
    }

    #[test]
    fn worktree_pr_tab_reflects_live_status() {
        use crate::commands::list::ci_status::{CiSource, CiStatus, PrRef, ReviewState};

        let status = |number: Option<PrRef>,
                      url: Option<&str>,
                      title: Option<&str>,
                      body: Option<&str>| PrStatus {
            ci_status: CiStatus::Passed,
            source: CiSource::PullRequest,
            is_stale: false,
            is_priming: false,
            url: url.map(String::from),
            number,
            review_state: Some(ReviewState::Approved),
            title: title.map(String::from),
            body: body.map(String::from),
            author: None,
            comment_count: None,
            updated_at: None,
        };
        // Build a row whose live `pr_status` slot carries a given state — what
        // the picker primes from the cache and then overwrites as the fetch lands.
        let row = |pr_status: Option<Option<PrStatus>>| {
            worktree_test_row("feature", Arc::new(DashMap::new()), pr_status)
        };

        // No result yet (outer `None`) → Loading; the pane shows a fetching hint.
        let loading = row(None);
        assert!(matches!(loading.pr_preview(), PrPreview::Loading));
        assert!(
            loading
                .render_pr_pane(loading.pr_preview(), 80)
                .contains("Fetching PR status")
        );

        // Cache reports no PR (`Some(None)`) → NoPr.
        let no_pr = row(Some(None));
        assert!(matches!(no_pr.pr_preview(), PrPreview::NoPr));
        assert!(
            no_pr
                .render_pr_pane(no_pr.pr_preview(), 80)
                .contains("has no PR")
        );

        // A cached PR with no title/body (an older cache entry) → the pane still
        // shows the reference, branch, and URL, with no description block.
        let bare = row(Some(Some(status(
            Some(PrRef::pr(42)),
            Some("https://github.com/o/r/pull/42"),
            None,
            None,
        ))));
        assert!(matches!(bare.pr_preview(), PrPreview::HasPr(..)));
        let pane = bare.render_pr_pane(bare.pr_preview(), 80);
        assert!(pane.contains("#42"), "reference: {pane:?}");
        assert!(pane.contains("feature"), "branch: {pane:?}");
        assert!(
            pane.contains("https://github.com/o/r/pull/42"),
            "url: {pane:?}"
        );
        // No body → no description block (it prefixes a blank line + reset).
        assert!(
            !pane.contains("\n\n\x1b[0m"),
            "no description block without a body: {pane:?}"
        );

        // A PR carrying title + body → the title rides the header and the body
        // renders flush as markdown, matching the `--prs` pane.
        let full = row(Some(Some(status(
            Some(PrRef::pr(7)),
            Some("https://github.com/o/r/pull/7"),
            Some("Fix the flaky retry"),
            Some("Adds a **bounded** retry."),
        ))));
        let pane = full.render_pr_pane(full.pr_preview(), 80);
        assert!(pane.contains("#7"), "reference: {pane:?}");
        assert!(pane.contains("Fix the flaky retry"), "title: {pane:?}");
        assert!(pane.contains("\n\n\x1b[0m"), "description block: {pane:?}");
        assert!(
            pane.contains("DESCRIPTION"),
            "cyan `DESCRIPTION` label heads the block: {pane:?}"
        );
        assert!(
            !pane.contains("\x1b[107m"),
            "renders flush, no gutter: {pane:?}"
        );
        assert!(
            pane.contains("bounded"),
            "description body rendered: {pane:?}"
        );
        assert!(pane.contains("\x1b[1m"), "markdown bold rendered: {pane:?}");
        assert!(!pane.contains("**"), "markdown markers consumed: {pane:?}");

        // Cached branch CI with no PR `number` → NoPr.
        let branch_ci = row(Some(Some(status(None, None, None, None))));
        assert!(matches!(branch_ci.pr_preview(), PrPreview::NoPr));
    }

    #[test]
    fn comments_tab_mirrors_pr_status_and_reads_the_shared_cache() {
        use crate::commands::list::ci_status::{CiSource, CiStatus, PrRef};

        // A worktree row's `comments` tab behaves like a `--prs` row's: with a
        // PR it reads the background-fetched thread from the shared cache (keyed
        // by branch name), and with no PR — or while CI is still loading — it
        // mirrors the `pr` tab's empty/loading states.
        let pr_status = |number: Option<PrRef>| {
            Some(Some(PrStatus {
                ci_status: CiStatus::Passed,
                source: CiSource::PullRequest,
                is_stale: false,
                is_priming: false,
                url: None,
                number,
                review_state: None,
                title: None,
                body: None,
                author: None,
                comment_count: None,
                updated_at: None,
            }))
        };
        let row = |slot: Option<Option<PrStatus>>, cache: PreviewCache| {
            worktree_test_row("feature", cache, slot)
        };

        // CI hasn't reported (None) → the shared "Fetching PR status…" hint (it
        // auto-resolves once the live status lands; see `PreviewNotifier`).
        let loading = row(None, Arc::new(DashMap::new()));
        let pane = loading.render_comments_pane(80);
        assert!(pane.contains("Fetching PR status"), "loading: {pane:?}");

        // No PR (Some(None)) → "has no PR", matching the `pr` tab.
        let no_pr = row(Some(None), Arc::new(DashMap::new()));
        assert!(
            no_pr.render_comments_pane(80).contains("has no PR"),
            "no-pr state"
        );

        // A PR with the thread already cached → the cached thread is shown.
        let cache: PreviewCache = Arc::new(DashMap::new());
        cache.insert(
            preview_cache_key(test_local_row_id("feature"), PreviewMode::Comments, 80),
            "@octocat\nLooks good\n".to_string(),
        );
        let with_thread = row(pr_status(Some(PrRef::pr(7))), Arc::clone(&cache));
        assert_eq!(
            with_thread.render_comments_pane(80),
            "@octocat\nLooks good\n",
            "cached thread served verbatim"
        );

        // A PR whose fetch hasn't landed → the shared `--prs` loading placeholder,
        // so a worktree row and a `--prs` row show the identical in-flight pane.
        let pending = row(pr_status(Some(PrRef::pr(7))), Arc::new(DashMap::new()));
        assert_eq!(
            pending.render_comments_pane(80),
            super::super::prs::pr_deferred_loading(PreviewMode::Comments),
            "cache miss falls back to the shared loading placeholder"
        );
    }

    #[test]
    fn worktree_pr_pane_shows_comment_count() {
        use crate::commands::list::ci_status::{CiSource, CiStatus, PrRef};

        let status = |comment_count: Option<u32>| PrStatus {
            ci_status: CiStatus::Passed,
            source: CiSource::PullRequest,
            is_stale: false,
            is_priming: false,
            url: Some("https://github.com/o/r/pull/7".into()),
            number: Some(PrRef::pr(7)),
            review_state: None,
            title: Some("Fix the flaky retry".into()),
            body: None,
            author: None,
            comment_count,
            updated_at: None,
        };

        // A PR with comments adds a cyan all-caps `COMMENTS` metadata line
        // carrying the count (same `field_label` styling as BRANCH/URL).
        let with = render_pr_pane_body("feature", PrRef::pr(7), &status(Some(3)), 80)
            .ansi_strip()
            .to_string();
        assert!(
            with.lines()
                .any(|l| l.contains("COMMENTS") && l.contains('3')),
            "comments line with count: {with:?}"
        );

        // No comments (zero is flattened to `None` at the mapping boundary, and an
        // older cache entry carries `None` too) → the line is skipped entirely.
        let without = render_pr_pane_body("feature", PrRef::pr(7), &status(None), 80)
            .ansi_strip()
            .to_string();
        assert!(
            !without.contains("COMMENTS"),
            "no comments line when absent: {without:?}"
        );
    }

    /// The worktree-row `pr` pane shows the PR author, the same as a `--prs`
    /// row's pane — `PrStatus` now carries it from the CI fetch. Absent author
    /// (older cache entry, forge without the field) skips the line.
    #[test]
    fn worktree_pr_pane_shows_author() {
        use crate::commands::list::ci_status::{CiSource, CiStatus, PrRef};

        let status = |author: Option<&str>| PrStatus {
            ci_status: CiStatus::Passed,
            source: CiSource::PullRequest,
            is_stale: false,
            is_priming: false,
            url: None,
            number: Some(PrRef::pr(7)),
            review_state: None,
            title: Some("Fix the flaky retry".into()),
            body: None,
            author: author.map(str::to_owned),
            comment_count: None,
            updated_at: None,
        };

        let with = render_pr_pane_body("feature", PrRef::pr(7), &status(Some("bob")), 80)
            .ansi_strip()
            .to_string();
        assert!(
            with.lines()
                .any(|l| l.contains("AUTHOR") && l.contains("@bob")),
            "author line: {with:?}"
        );

        let without = render_pr_pane_body("feature", PrRef::pr(7), &status(None), 80)
            .ansi_strip()
            .to_string();
        assert!(
            !without.contains("AUTHOR"),
            "no author line when absent: {without:?}"
        );
    }

    #[test]
    fn preview_assembles_tab_bar_and_pr_pane() {
        use crate::commands::list::ci_status::{CiSource, CiStatus, PrRef, ReviewState};

        // A worktree row whose live status carries a PR with title + body.
        let row = worktree_test_row(
            "feature",
            Arc::new(DashMap::new()),
            Some(Some(PrStatus {
                ci_status: CiStatus::Passed,
                source: CiSource::PullRequest,
                is_stale: false,
                is_priming: false,
                url: Some("https://github.com/o/r/pull/7".into()),
                number: Some(PrRef::pr(7)),
                review_state: Some(ReviewState::Approved),
                title: Some("Fix the flaky retry".into()),
                body: Some("Adds a **bounded** retry.".into()),
                author: None,
                comment_count: None,
                updated_at: None,
            })),
        );

        // In Pr mode, `render_preview` assembles the tab bar plus the worktree PR
        // pane — the dispatch arm `SkimItem::preview` reaches once the picker-state
        // state selects mode 7. The pane shows the title and the markdown body.
        let pr_pane = row.render_preview(PreviewMode::Pr, WIDE, 24);
        // Strip ANSI before checking the tab labels: the active `pr` tab is
        // styled, so `7: pr` carries SGR escapes in the raw string (the bar's own
        // test, `test_render_preview_tabs`, snapshots the styled form).
        let bar = pr_pane.ansi_strip().to_string();
        assert!(bar.contains("7: pr"), "pr tab: {bar:?}");
        assert!(bar.contains("8: comments"), "comments tab: {bar:?}");
        assert!(
            pr_pane.contains("Fix the flaky retry"),
            "title: {pr_pane:?}"
        );
        assert!(
            !pr_pane.contains("\x1b[107m"),
            "description renders flush, no gutter: {pr_pane:?}"
        );
        assert!(
            pr_pane.contains("bounded"),
            "description body rendered: {pr_pane:?}"
        );

        // `SkimItem::preview` reads the default in-memory mode (UnifiedDiff,
        // since no tab switch happens in this test) and delegates to
        // `render_preview`, exercising the wrapper and the non-pr dispatch arm
        // (cache miss → loading placeholder).
        let _state =
            super::super::preview::PreviewState::new(super::super::preview::PreviewLayout::Right);
        let ctx = PreviewContext {
            query: "",
            cmd_query: "",
            width: 80,
            height: 24,
            current_index: 0,
            current_selection: "",
            selected_indices: &[],
            selections: &[],
        };
        let ItemPreview::AnsiText(text) = row.preview(ctx) else {
            panic!("expected AnsiText preview");
        };
        assert!(text.contains("diff"), "tab bar present: {text:?}");
        assert!(
            text.contains("Loading complete diff"),
            "non-pr arm placeholder: {text:?}"
        );
    }

    #[test]
    fn preview_caps_a_pane_longer_than_skim_can_scroll() {
        // skim's scroll offset is a `u16`, so the tail of a longer pane is
        // unreachable and unannounced (#3958, where the same ceiling was a line
        // count skim unwrapped and the picker aborted outright). A `git diff
        // <default>...<branch>` on a long-lived branch clears 65,535 lines on
        // its own.
        let cache: PreviewCache = Arc::new(DashMap::new());
        let row = worktree_test_row("feature", Arc::clone(&cache), None);
        cache.insert(
            preview_cache_key(row.preview_key(), PreviewMode::BranchDiff, WIDE),
            "+ a line of diff\n".repeat(70_000),
        );

        let pane = row.render_preview(PreviewMode::BranchDiff, WIDE, 24);
        let lines = pane.lines().count();
        // The pane opens with the tab bar, so the notice is a few lines in; the
        // head is what an assertion failure needs to show (the body is a
        // megabyte of diff).
        let head = pane.lines().take(6).collect::<Vec<_>>().join("\n");
        assert!(
            lines < u16::MAX as usize,
            "pane must stay inside skim's u16 scroll range: {lines} lines"
        );
        assert!(
            head.contains("Preview truncated"),
            "truncation is stated above the pane: {head:?}"
        );

        // A pane under the cap is handed through whole, notice-free.
        cache.insert(
            preview_cache_key(row.preview_key(), PreviewMode::BranchDiff, WIDE),
            "+ a line of diff\n".repeat(10),
        );
        let short = row.render_preview(PreviewMode::BranchDiff, WIDE, 24);
        assert!(
            !short.contains("Preview truncated"),
            "no notice under the cap: {short:?}"
        );

        // Exactly the budget, newline-terminated: the cut point is the end of
        // the body, so nothing is dropped and nothing is claimed.
        cache.insert(
            preview_cache_key(row.preview_key(), PreviewMode::BranchDiff, WIDE),
            "+ a line of diff\n".repeat(MAX_PREVIEW_LINES),
        );
        let exact = row.render_preview(PreviewMode::BranchDiff, WIDE, 24);
        let exact_head = exact.lines().take(6).collect::<Vec<_>>().join("\n");
        assert!(
            !exact_head.contains("Preview truncated"),
            "no notice at the cap: {exact_head:?}"
        );
    }

    #[test]
    fn pr_pane_is_memoized_until_the_slot_is_invalidated() {
        use crate::commands::list::ci_status::{CiSource, CiStatus, PrRef, ReviewState};

        let status = |title: &str| {
            Some(Some(PrStatus {
                ci_status: CiStatus::Passed,
                source: CiSource::PullRequest,
                is_stale: false,
                is_priming: false,
                url: Some("https://github.com/o/r/pull/7".into()),
                number: Some(PrRef::pr(7)),
                review_state: Some(ReviewState::Approved),
                title: Some(title.into()),
                body: Some("body".into()),
                author: None,
                comment_count: None,
                updated_at: None,
            }))
        };
        // Share the cache and slot Arcs so the test can mutate the slot and
        // invalidate the entry the way the collect handler's `on_update` does.
        let cache: PreviewCache = Arc::new(DashMap::new());
        let slot: PrStatusSlot = Arc::new(Mutex::new(status("First title")));
        let local = test_local_checkout("feature");
        let key = preview_cache_key(PickerRowId::local(&local.item), PreviewMode::Pr, 80);
        let row = PickerRow {
            search_base: String::new(),
            gutter: '@',
            rendered: Arc::new(Mutex::new(String::new())),
            branch_name: "feature".into(),
            output_token: "feature".into(),
            subject: PickerRowSubject::Local(local),
            preview_cache: Arc::clone(&cache),
            pr_status: Arc::clone(&slot),
            notifier: PreviewNotifier::detached(),
        };

        // First render populates the shared cache.
        assert!(
            row.render_preview(PreviewMode::Pr, 80, 24)
                .contains("First title")
        );
        assert!(cache.contains_key(&key), "render populates the cache");

        // The slot changes but the entry is NOT invalidated → the cached render
        // is reused, proving the markdown render didn't re-run.
        *slot.lock().unwrap() = status("Second title");
        let served = row.render_preview(PreviewMode::Pr, 80, 24);
        assert!(
            served.contains("First title"),
            "served from cache: {served:?}"
        );
        assert!(
            !served.contains("Second title"),
            "not re-rendered: {served:?}"
        );

        // Invalidating the entry (what `on_update` does on a slot change) makes
        // the next render reflect the new slot.
        cache.remove(&key);
        let refreshed = row.render_preview(PreviewMode::Pr, 80, 24);
        assert!(
            refreshed.contains("Second title"),
            "re-rendered after invalidation: {refreshed:?}"
        );
    }

    /// Helper: build a test repo with `main` at the initial commit, then a
    /// second commit so branches can diverge from it.
    fn repo_with_main() -> (worktrunk::testing::TestRepo, Repository) {
        let t = worktrunk::testing::TestRepo::with_initial_commit();
        let repo = Repository::at(t.path()).unwrap();
        // Add a second commit on main so later branches have a merge base
        // with a real parent (otherwise `rev-list main...HEAD` walks back
        // to the initial commit unconditionally).
        std::fs::write(t.path().join("main2.txt"), "main2").unwrap();
        repo.run_command(&["add", "main2.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "main2"]).unwrap();
        (t, repo)
    }

    /// Local main lags its upstream, `origin-main`, by "upstream commit", and
    /// `feature` adds "feature commit" on top of the upstream tip.
    fn repo_with_lagging_main() -> (worktrunk::testing::TestRepo, Repository) {
        let (t, repo) = repo_with_main();
        repo.run_command(&["branch", "origin-main"]).unwrap();
        repo.run_command(&["checkout", "origin-main"]).unwrap();
        std::fs::write(t.path().join("upstream.txt"), "from upstream\n").unwrap();
        repo.run_command(&["add", "upstream.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "upstream commit"])
            .unwrap();
        repo.run_command(&["checkout", "-b", "feature"]).unwrap();
        std::fs::write(t.path().join("feature.txt"), "feature work\n").unwrap();
        repo.run_command(&["add", "feature.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "feature commit"])
            .unwrap();
        repo.run_command(&["branch", "--set-upstream-to=origin-main", "main"])
            .unwrap();
        (t, repo)
    }

    fn item_at(repo: &Repository, branch: &str) -> ListItem {
        let head = repo
            .run_command(&["rev-parse", branch])
            .unwrap()
            .trim()
            .to_string();
        ListItem::new_branch(head, branch.to_string())
    }

    #[test]
    fn branch_diff_empty_when_no_commits_ahead() {
        // A branch at the same commit as main has no commits ahead — the
        // empty-diff fallback message should fire.
        let (_t, repo) = repo_with_main();
        repo.run_command(&["branch", "parity"]).unwrap();
        let item = item_at(&repo, "parity");
        let output = PickerRow::compute_branch_diff_preview(&repo, &item, 80);
        assert!(
            output.contains("has no file changes vs"),
            "expected empty-diff fallback, got: {output:?}"
        );
    }

    #[test]
    fn branch_diff_shows_diff_when_commits_ahead() {
        // A branch with a unique commit should produce a non-empty diff.
        let (t, repo) = repo_with_main();
        repo.run_command(&["checkout", "-b", "feature"]).unwrap();
        std::fs::write(t.path().join("feat.txt"), "feature\n").unwrap();
        repo.run_command(&["add", "feat.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "feat"]).unwrap();
        let item = item_at(&repo, "feature");
        let output = PickerRow::compute_branch_diff_preview(&repo, &item, 80);
        assert!(
            output.contains("feat.txt"),
            "expected diff to mention feat.txt, got: {output:?}"
        );
    }

    #[test]
    fn branch_diff_with_several_merge_bases() {
        // Criss-cross merges give `main` and `feature` two merge bases.
        // `git diff-tree --merge-base` refuses that; the preview diffs from
        // one resolved merge base, as `git diff main...feature` does.
        let (t, repo) = repo_with_main();
        let commit = |file: &str| {
            std::fs::write(t.path().join(file), file).unwrap();
            repo.run_command(&["add", file]).unwrap();
            repo.run_command(&["commit", "--message", file]).unwrap();
            repo.run_command(&["rev-parse", "HEAD"])
                .unwrap()
                .trim()
                .to_string()
        };
        repo.run_command(&["branch", "feature"]).unwrap();
        let main_side = commit("main-side.txt");
        repo.run_command(&["checkout", "feature"]).unwrap();
        let feature_side = commit("feature-side.txt");
        repo.run_command(&["merge", "--no-edit", &main_side])
            .unwrap();
        commit("feature-only.txt");
        repo.run_command(&["checkout", "main"]).unwrap();
        repo.run_command(&["merge", "--no-edit", &feature_side])
            .unwrap();
        let bases = repo
            .run_command(&["merge-base", "--all", "main", "feature"])
            .unwrap();
        assert_eq!(bases.lines().count(), 2, "fixture needs two merge bases");

        let item = item_at(&repo, "feature");
        let output = PickerRow::compute_branch_diff_preview(&repo, &item, 80);
        assert!(
            output.contains("feature-only.txt"),
            "expected the branch diff, got: {output:?}"
        );
    }

    #[test]
    fn unified_diff_is_net_change_and_subsidiary_diffs_include_untracked() {
        use crate::commands::list::model::WorktreeData;

        let (t, repo) = repo_with_main();
        let shared = t.path().join("shared.txt");
        std::fs::write(&shared, "base\n").unwrap();
        repo.run_command(&["add", "shared.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "add shared file"])
            .unwrap();

        repo.run_command(&["checkout", "-b", "feature"]).unwrap();
        std::fs::write(&shared, "committed\n").unwrap();
        repo.run_command(&["add", "shared.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "change shared file"])
            .unwrap();

        // Reverse the committed edit in the working tree, so the complete diff
        // must cancel it while each subsidiary pane still shows its side.
        std::fs::write(&shared, "base\n").unwrap();
        std::fs::write(t.path().join("untracked.txt"), "loose\n").unwrap();
        repo.run_command(&["config", "status.showUntrackedFiles", "no"])
            .unwrap();

        let item = as_worktree(item_at(&repo, "feature"), t.path(), WorktreeData::default());

        let real_index = repo.current_worktree().git_dir().unwrap().join("index");
        let index_before = std::fs::read(&real_index).unwrap();
        let unified = PickerRow::compute_unified_diff_preview(&repo, &item, 80);
        let working = PickerRow::compute_working_tree_preview(&repo, &item, 80);
        let committed = PickerRow::compute_branch_diff_preview(&repo, &item, 80);
        let index_after = std::fs::read(&real_index).unwrap();

        assert!(
            unified.contains("untracked.txt"),
            "complete diff includes untracked files: {unified:?}"
        );
        assert!(
            !unified.contains("shared.txt"),
            "opposing committed and working changes cancel in the net diff: {unified:?}"
        );
        assert!(
            working.contains("shared.txt") && working.contains("untracked.txt"),
            "working pane shows both the reversal and untracked file: {working:?}"
        );
        assert!(
            committed.contains("shared.txt") && !committed.contains("untracked.txt"),
            "committed pane excludes worktree-only content: {committed:?}"
        );
        assert_eq!(
            index_after, index_before,
            "preview computation must leave the real index byte-identical"
        );
    }

    #[test]
    fn worktree_diff_surfaces_full_diff_command_failure() {
        use crate::commands::list::model::WorktreeData;

        let (t, repo) = repo_with_main();
        std::fs::write(t.path().join(".gitattributes"), "*.txt diff=explode\n").unwrap();
        std::fs::write(t.path().join("tracked.txt"), "base\n").unwrap();
        repo.run_command(&["add", ".gitattributes", "tracked.txt"])
            .unwrap();
        repo.run_command(&["commit", "-m", "add textconv fixture"])
            .unwrap();
        repo.run_command(&["config", "diff.explode.textconv", "false"])
            .unwrap();
        std::fs::write(t.path().join("tracked.txt"), "changed\n").unwrap();

        let item = as_worktree(item_at(&repo, "main"), t.path(), WorktreeData::default());

        let unified = PickerRow::compute_unified_diff_preview(&repo, &item, 80);
        let working = PickerRow::compute_working_tree_preview(&repo, &item, 80);
        assert!(
            unified.contains("Could not load the complete diff"),
            "a failed full diff must not leave a plausible stat-only pane: {unified:?}"
        );
        assert!(
            working.contains("Could not load the working-tree diff"),
            "working pane must report the failed full diff: {working:?}"
        );
    }

    #[test]
    fn branch_diff_orphan_shows_full_content() {
        // An orphan branch shares no history with the comparison base, so its
        // three-dot diff has no merge base. The pane must fall back to the
        // orphan's full content (vs the empty tree) rather than "no file
        // changes" — matching the dim signal, which keeps tab 3 available for
        // orphans.
        let (t, repo) = repo_with_main();
        repo.run_command(&["checkout", "--orphan", "orphan-feature"])
            .unwrap();
        repo.run_command(&["rm", "-rf", "."]).unwrap();
        std::fs::write(t.path().join("orphan.txt"), "orphan\n").unwrap();
        repo.run_command(&["add", "orphan.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "orphan root"]).unwrap();
        let item = item_at(&repo, "orphan-feature");
        let output = PickerRow::compute_branch_diff_preview(&repo, &item, 80);
        assert!(
            output.contains("orphan.txt"),
            "orphan pane should show full content, got: {output:?}"
        );
    }

    #[test]
    fn branch_diff_uses_upstream_aware_base() {
        // When the local default lags its upstream, the pane must diff against
        // the upstream tip (the comparison base), not the stale local default —
        // otherwise it shows upstream commits as this branch's own changes.
        let (_t, repo) = repo_with_lagging_main();
        let item = item_at(&repo, "feature");
        let output = PickerRow::compute_branch_diff_preview(&repo, &item, 80);
        assert!(
            output.contains("feature.txt"),
            "expected feature.txt, got: {output:?}"
        );
        assert!(
            !output.contains("upstream.txt"),
            "must diff vs the upstream-aware base, not the stale local default; got: {output:?}"
        );
    }

    #[test]
    fn prime_comparison_base_feeds_branch_diff_spec() {
        // Priming the comparison base from the collector's already-captured
        // snapshot must seed the same upstream-aware base the lazy path would
        // resolve, so the preview pane reuses that scan instead of capturing
        // its own. Local main lags origin-main, so the base is origin-main,
        // not the stale local.
        let (_t, repo) = repo_with_lagging_main();

        let head = repo
            .run_command(&["rev-parse", "refs/heads/feature"])
            .unwrap();
        let snapshot = repo.capture_refs().unwrap();
        repo.prime_comparison_base(&snapshot);

        let spec = repo
            .branch_diff_spec(head.trim())
            .expect("primed base resolves a spec");
        assert_eq!(
            spec.base_name, "origin-main",
            "primed base must be the upstream-aware comparison base, got: {:?}",
            spec.base_name
        );
    }

    #[test]
    fn diff_preview_fences_flag_like_refs() {
        // A ref whose name starts with `-` must reach git as a positional, not
        // an option. Without the `--end-of-options` fence, `git diff-tree <sha>
        // -weird` misparses `-weird` as a flag and errors out; the fence lets
        // it resolve as a ref. `git branch` rejects leading-dash names, so the
        // ref is created via `update-ref`.
        let (t, repo) = repo_with_main();
        std::fs::write(t.path().join("fenced.txt"), "fenced\n").unwrap();
        repo.run_command(&["add", "fenced.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "fenced commit"])
            .unwrap();
        let head = repo.run_command(&["rev-parse", "HEAD"]).unwrap();
        let root = repo.run_command(&["rev-parse", "HEAD~1"]).unwrap();
        repo.run_command(&["update-ref", "refs/heads/-weird", head.trim()])
            .unwrap();

        let out = repo
            .prepare_diff(root.trim(), "-weird")
            .capture_stat_and_patch(80)
            .expect("diff commands succeed")
            .expect("non-empty diff between the two refs");
        assert!(
            out.contains("fenced.txt"),
            "the --end-of-options fence must let `-weird` resolve as a ref; got: {out:?}"
        );
    }

    #[test]
    fn working_tree_preview_clean_worktree_headline() {
        // A worktree with no uncommitted changes renders the empty-state
        // headline (the diff body is `None`).
        use crate::commands::list::model::WorktreeData;

        let (t, repo) = repo_with_main();
        let item = as_worktree(item_at(&repo, "main"), t.path(), WorktreeData::default());

        let output = PickerRow::compute_working_tree_preview(&repo, &item, 80);
        assert!(
            output.contains("main") && output.contains("has no working-tree changes"),
            "expected clean-worktree headline, got: {output:?}"
        );
    }

    #[test]
    fn branch_diff_cache_short_circuits_recompute() {
        // Pre-populate the disk cache with a sentinel value, then call
        // compute — a hit must return the sentinel verbatim instead of
        // running git diff. Proves the SHA + width key is the lookup path
        // and that a hit short-circuits before preparing or running a diff.
        let (t, repo) = repo_with_main();
        repo.run_command(&["checkout", "-b", "feature"]).unwrap();
        std::fs::write(t.path().join("real.txt"), "real\n").unwrap();
        repo.run_command(&["add", "real.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "real"]).unwrap();
        let item = item_at(&repo, "feature");

        let base_sha = repo.branch_diff_spec(item.head()).unwrap().cache_sha;
        let sentinel = "SENTINEL_FROM_CACHE";
        super::preview_cache::write_branch_diff(
            &repo,
            &base_sha,
            item.head(),
            80,
            &super::preview_cache::BranchDiffCacheEntry {
                body: Some(sentinel.to_string()),
            },
        );

        let output = PickerRow::compute_branch_diff_preview(&repo, &item, 80);
        assert_eq!(output, sentinel, "cache hit must return cached value");
    }

    #[test]
    fn branch_diff_cache_hit_renders_own_branch_name() {
        // Regression: the cache key is (base_sha, head_sha, width) — no
        // branch name — so branches parked at the same commit (common when
        // merged branches are reset to main's tip) share one entry.
        // The empty-diff headline names the row's branch, so it must render
        // on read; caching the finished pane served the first writer's name
        // ("alpha has no file changes vs main") under every same-SHA row.
        let (_t, repo) = repo_with_main();
        repo.run_command(&["branch", "alpha"]).unwrap();
        repo.run_command(&["branch", "beta"]).unwrap();

        let alpha = item_at(&repo, "alpha");
        let first = PickerRow::compute_branch_diff_preview(&repo, &alpha, 80);
        assert!(
            first.contains("alpha") && first.contains("has no file changes"),
            "expected alpha's empty-diff headline, got: {first:?}"
        );

        // beta shares (base, head) with alpha, so its read hits alpha's entry.
        let beta = item_at(&repo, "beta");
        let base_sha = repo.branch_diff_spec(beta.head()).unwrap().cache_sha;
        assert!(
            super::preview_cache::read_branch_diff(&repo, &base_sha, beta.head(), 80).is_some(),
            "precondition: beta's key must already be populated by alpha's compute"
        );
        let second = PickerRow::compute_branch_diff_preview(&repo, &beta, 80);
        assert!(
            second.contains("beta") && !second.contains("alpha"),
            "cache hit must render the reading row's branch name, got: {second:?}"
        );
    }

    #[test]
    fn branch_diff_cache_writeback_on_miss() {
        // After a miss, the next call's cache key must be populated. Width
        // is part of the key, so a different width still misses.
        let (t, repo) = repo_with_main();
        repo.run_command(&["checkout", "-b", "feature"]).unwrap();
        std::fs::write(t.path().join("wb.txt"), "wb\n").unwrap();
        repo.run_command(&["add", "wb.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "wb"]).unwrap();
        let item = item_at(&repo, "feature");

        let base_sha = repo.branch_diff_spec(item.head()).unwrap().cache_sha;

        assert!(
            super::preview_cache::read_branch_diff(&repo, &base_sha, item.head(), 80).is_none()
        );
        let _ = PickerRow::compute_branch_diff_preview(&repo, &item, 80);
        assert!(
            super::preview_cache::read_branch_diff(&repo, &base_sha, item.head(), 80).is_some()
        );
        // Different width: miss.
        assert!(
            super::preview_cache::read_branch_diff(&repo, &base_sha, item.head(), 100).is_none()
        );
    }

    #[test]
    fn log_cache_writeback_on_miss() {
        // First call populates the cache; the entry must exist after.
        // Width is part of the key, so a different width still misses.
        let (t, repo) = repo_with_main();
        repo.run_command(&["checkout", "-b", "feature"]).unwrap();
        std::fs::write(t.path().join("log.txt"), "x\n").unwrap();
        repo.run_command(&["add", "log.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "log"]).unwrap();
        let item = item_at(&repo, "feature");

        assert!(super::preview_cache::read_log(&repo, item.head(), 80, 24).is_none());
        let _ = PickerRow::compute_log_preview(&repo, &item, 80, 24).0;
        let entry = super::preview_cache::read_log(&repo, item.head(), 80, 24)
            .expect("cache populated after first compute");
        assert!(
            !entry.raw_log.is_empty(),
            "cached raw log should be non-empty"
        );
        assert!(
            super::preview_cache::read_log(&repo, item.head(), 100, 24).is_none(),
            "different width still misses"
        );
    }

    #[test]
    fn log_orphan_shows_its_commits() {
        // An orphan branch shares no history with the default branch, so
        // `git merge-base` exits 1. That is "no common ancestor", not a
        // failure: every commit is the branch's own and shows bright.
        let (t, repo) = repo_with_main();
        repo.run_command(&["checkout", "--orphan", "orphan-feature"])
            .unwrap();
        repo.run_command(&["rm", "-rf", "."]).unwrap();
        std::fs::write(t.path().join("orphan.txt"), "orphan\n").unwrap();
        repo.run_command(&["add", "orphan.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "orphan root"]).unwrap();
        let item = item_at(&repo, "orphan-feature");
        let output = PickerRow::compute_log_preview(&repo, &item, 80, 24).0;
        let subject_line = output
            .lines()
            .find(|l| l.contains("orphan root"))
            .unwrap_or_else(|| panic!("orphan log should list its commit, got: {output:?}"));
        assert!(
            subject_line.contains("\x1b[1;32m"),
            "orphan commit should be bright, got: {subject_line:?}"
        );
    }

    #[test]
    fn log_dims_upstream_commits_when_local_main_lags() {
        // The split must use the upstream tip, as the committed tab does;
        // against the stale local main, the upstream commit shows bright, as
        // the branch's own.
        let (_t, repo) = repo_with_lagging_main();
        let item = item_at(&repo, "feature");
        let is_bright = |subject: &str| {
            let output = PickerRow::compute_log_preview(&repo, &item, 80, 24).0;
            output
                .lines()
                .find(|l| l.contains(subject))
                .unwrap_or_else(|| panic!("log should list {subject:?}, got: {output:?}"))
                // Git's yellow hash, which dimming strips.
                .contains("\x1b[33m")
        };
        assert!(is_bright("feature commit"));
        assert!(!is_bright("upstream commit"));

        // The split follows the upstream as it moves, on the same `Repository`.
        repo.run_command(&["branch", "-f", "origin-main", "feature"])
            .unwrap();
        assert!(!is_bright("feature commit"));
    }

    #[test]
    fn log_cache_dim_split_tracks_main_advance() {
        // Regression for worktrunk-bot's review on PR #2628: the cache key
        // is only `(branch_head_sha, w, h)` — main's SHA isn't included —
        // so a `git fetch` advancing the default branch must NOT serve
        // stale dim/bright styling. The dim split runs on every call from
        // a fresh `merge-base` + `rev-list`, even on cache hit.
        //
        // Setup: feature branches off main, gets a unique commit, then
        // main advances to include that commit. Before main advances,
        // feature's commit is "unique" (bright). After main advances and
        // contains the commit, it's no longer unique (dim).
        let (t, repo) = repo_with_main();
        repo.run_command(&["checkout", "-b", "feature"]).unwrap();
        std::fs::write(t.path().join("f.txt"), "feat\n").unwrap();
        repo.run_command(&["add", "f.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "feature commit"])
            .unwrap();
        let feature_head = repo
            .run_command(&["rev-parse", "feature"])
            .unwrap()
            .trim()
            .to_string();
        let item = ListItem::new_branch(feature_head.clone(), "feature".to_string());

        // The dim/bright signal we check is the bold-green branch
        // decoration `\x1b[1;32m` — `git log --format=%C(auto)%d` colors
        // the branch name (e.g. `feature`) bold-green when bright, and
        // `process_log_with_dimming`'s dim path runs `display.ansi_strip()`
        // which removes that escape. The dim SGR `\x1b[2m` is unsuitable
        // because `format_log_output` already wraps every relative-time
        // column in dim, so it appears even in bright lines.
        let before = PickerRow::compute_log_preview(&repo, &item, 80, 24).0;
        let before_subject_line = before
            .lines()
            .find(|l| l.contains("feature commit"))
            .expect("subject line present before advance");
        assert!(
            before_subject_line.contains("\x1b[1;32m"),
            "before main advance, unique commit should be bright (bold-green branch decoration present), got: {before_subject_line:?}"
        );

        // Advance main to include feature's commit. Same `feature_head`,
        // same cache key — but the dim split now changes because rev-list
        // returns no unique commits.
        repo.run_command(&["checkout", "main"]).unwrap();
        repo.run_command(&["merge", "--ff-only", "feature"])
            .unwrap();
        repo.run_command(&["checkout", "feature"]).unwrap();

        let after = PickerRow::compute_log_preview(&repo, &item, 80, 24).0;
        let after_subject_line = after
            .lines()
            .find(|l| l.contains("feature commit"))
            .expect("subject line present after advance");
        assert!(
            !after_subject_line.contains("\x1b[1;32m"),
            "after main advance, commit should be dimmed (bold-green stripped by dim path), got: {after_subject_line:?}"
        );
    }

    #[test]
    fn upstream_diff_cache_short_circuits_recompute() {
        let (_t, repo) = repo_with_tracked_pair();
        let item = item_at(&repo, "feature");
        let upstream_sha = repo
            .run_command(&["rev-parse", "upstream-base"])
            .unwrap()
            .trim()
            .to_string();
        let sentinel = "SENTINEL_UPSTREAM_VALUE";
        super::preview_cache::write_upstream_diff(
            &repo,
            item.head(),
            &upstream_sha,
            80,
            &super::preview_cache::UpstreamDiffCacheEntry {
                ahead: 0,
                behind: 0,
                body: Some(sentinel.to_string()),
            },
        );

        let output = PickerRow::compute_upstream_diff_preview(&repo, &item, 80);
        assert_eq!(output, sentinel);
    }

    #[test]
    fn upstream_diff_cache_hit_renders_own_branch_name() {
        // Same sharing rule as the branch diff: the key is (branch_sha,
        // upstream_sha, width), so two branches tracking the same upstream
        // from the same commit share one entry, and the headline must name
        // the reading row's branch, not the first writer's.
        let (_t, repo) = repo_with_tracked_pair();
        repo.run_command(&["branch", "beta"]).unwrap();
        repo.run_command(&["branch", "--set-upstream-to=upstream-base", "beta"])
            .unwrap();

        let first = PickerRow::compute_upstream_diff_preview(&repo, &item_at(&repo, "feature"), 80);
        assert!(
            first.contains("feature") && first.contains("is up to date with upstream"),
            "expected feature's up-to-date headline, got: {first:?}"
        );

        let second = PickerRow::compute_upstream_diff_preview(&repo, &item_at(&repo, "beta"), 80);
        assert!(
            second.contains("beta") && !second.contains("feature"),
            "cache hit must render the reading row's branch name, got: {second:?}"
        );
    }

    #[test]
    fn upstream_diff_no_tracking_branch() {
        // Branch with no configured upstream should hit the no-upstream path
        // via non-zero exit from `git rev-list --left-right --count HEAD...@{u}`.
        let (_t, repo) = repo_with_main();
        repo.run_command(&["branch", "orphan"]).unwrap();
        let item = item_at(&repo, "orphan");
        let output = PickerRow::compute_upstream_diff_preview(&repo, &item, 80);
        assert!(
            output.contains("has no upstream tracking branch"),
            "expected no-upstream message, got: {output:?}"
        );
    }

    /// Sets up a branch that tracks another local branch, so `@{u}` resolves
    /// without needing a remote. This covers all four ahead/behind shapes.
    fn repo_with_tracked_pair() -> (worktrunk::testing::TestRepo, Repository) {
        let (t, repo) = repo_with_main();
        repo.run_command(&["branch", "upstream-base"]).unwrap();
        repo.run_command(&["checkout", "-b", "feature"]).unwrap();
        repo.run_command(&["branch", "--set-upstream-to=upstream-base"])
            .unwrap();
        (t, repo)
    }

    #[test]
    fn upstream_diff_up_to_date() {
        let (_t, repo) = repo_with_tracked_pair();
        let item = item_at(&repo, "feature");
        let output = PickerRow::compute_upstream_diff_preview(&repo, &item, 80);
        assert!(
            output.contains("is up to date with upstream"),
            "expected up-to-date message, got: {output:?}"
        );
    }

    #[test]
    fn upstream_diff_ahead_only() {
        let (t, repo) = repo_with_tracked_pair();
        std::fs::write(t.path().join("ahead.txt"), "ahead\n").unwrap();
        repo.run_command(&["add", "ahead.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "ahead"]).unwrap();
        let item = item_at(&repo, "feature");
        let output = PickerRow::compute_upstream_diff_preview(&repo, &item, 80);
        assert!(
            output.contains("ahead.txt"),
            "expected diff to mention ahead.txt, got: {output:?}"
        );
    }

    #[test]
    fn upstream_diff_behind_only() {
        let (t, repo) = repo_with_tracked_pair();
        // Advance the upstream (upstream-base) past feature
        repo.run_command(&["checkout", "upstream-base"]).unwrap();
        std::fs::write(t.path().join("behind.txt"), "behind\n").unwrap();
        repo.run_command(&["add", "behind.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "behind"]).unwrap();
        repo.run_command(&["checkout", "feature"]).unwrap();
        let item = item_at(&repo, "feature");
        let output = PickerRow::compute_upstream_diff_preview(&repo, &item, 80);
        assert!(
            output.contains("behind.txt"),
            "expected diff to mention behind.txt, got: {output:?}"
        );
    }

    #[test]
    fn upstream_diff_diverged() {
        let (t, repo) = repo_with_tracked_pair();
        // feature has a unique commit
        std::fs::write(t.path().join("feat.txt"), "feat\n").unwrap();
        repo.run_command(&["add", "feat.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "feat"]).unwrap();
        // upstream-base has a unique commit
        repo.run_command(&["checkout", "upstream-base"]).unwrap();
        std::fs::write(t.path().join("upstream.txt"), "upstream\n").unwrap();
        repo.run_command(&["add", "upstream.txt"]).unwrap();
        repo.run_command(&["commit", "-m", "upstream"]).unwrap();
        repo.run_command(&["checkout", "feature"]).unwrap();
        let item = item_at(&repo, "feature");
        let output = PickerRow::compute_upstream_diff_preview(&repo, &item, 80);
        // Diverged shows this branch's unique changes (merge-base..head), not
        // upstream's.
        assert!(
            output.contains("feat.txt") && !output.contains("upstream.txt"),
            "expected the branch's side of the diverged diff, got: {output:?}"
        );
    }

    #[test]
    fn upstream_diff_empty_diff_headlines() {
        // Commits that change no files (--allow-empty) exercise the three
        // count states whose diff body is empty, so the headline renders
        // from the cached ahead/behind counts.
        let (_t, repo) = repo_with_tracked_pair();

        // Ahead only, no file changes.
        repo.run_command(&["commit", "--allow-empty", "-m", "empty-ahead"])
            .unwrap();
        let output =
            PickerRow::compute_upstream_diff_preview(&repo, &item_at(&repo, "feature"), 80);
        assert!(
            output.contains("has no unpushed file changes"),
            "expected ahead-only empty-diff headline, got: {output:?}"
        );

        // Diverged, no unique file changes on either side.
        repo.run_command(&["checkout", "upstream-base"]).unwrap();
        repo.run_command(&["commit", "--allow-empty", "-m", "empty-upstream"])
            .unwrap();
        repo.run_command(&["checkout", "feature"]).unwrap();
        let output =
            PickerRow::compute_upstream_diff_preview(&repo, &item_at(&repo, "feature"), 80);
        assert!(
            output.contains("has diverged (⇡1 ⇣1) but no unique file changes"),
            "expected diverged empty-diff headline, got: {output:?}"
        );

        // Behind only: feature back at main, upstream keeps its empty commit.
        repo.run_command(&["reset", "--keep", "main"]).unwrap();
        let output =
            PickerRow::compute_upstream_diff_preview(&repo, &item_at(&repo, "feature"), 80);
        assert!(
            output.contains("is behind upstream (⇣1) but no file changes"),
            "expected behind-only empty-diff headline, got: {output:?}"
        );
    }

    #[test]
    fn test_render_preview_tabs_ansi_codes() {
        // Test that ANSI escape sequences properly reset to prevent style bleeding.
        // The per-tab `{reset}` is appended in the full bar regardless of a
        // tab's internal styling, so the reset/divider counts hold whether a tab
        // is active (bold + underlined label), inactive-available (unstyled, the
        // one case with no SGR of its own), or empty (dim label — here tabs 7 pr
        // and 8 comments). WIDE forces the full (not compact) bar.
        let output = render_preview_tabs(
            PreviewMode::WorkingTree,
            TabAvailability::worktree(CONTENT_FULL, true, true, false),
            WIDE,
        );

        let first_line = output.lines().next().unwrap();
        let second_line = output.lines().nth(1).unwrap();

        // Each styled tab should end with a full reset (\x1b[0m) before the divider
        // This prevents bold/dim from bleeding into the dividers, which carry
        // their own dim and close it themselves.
        let full_reset = "\x1b[0m";

        // Count resets - should have one after each of the 8 tabs
        assert_eq!(first_line.matches(full_reset).count(), 8);

        // Each segment is the number, then the label with whatever style it
        // carries, then a full reset — so a divider always follows one, whether
        // or not the label opened a style of its own.
        let parts: Vec<&str> = first_line.split(TAB_DIVIDER).collect();
        assert_eq!(parts.len(), 8);
        assert!(parts.iter().all(|part| part.ends_with(full_reset)));

        // Controls line should end with full reset to ensure clean state for preview content
        assert!(second_line.ends_with(full_reset));
    }
}
