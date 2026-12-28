//! Preview mode and layout management.
//!
//! Tracks the active preview tab (in process memory) and selects the preview
//! layout for the interactive selector.

use std::sync::atomic::{AtomicBool, AtomicI8, AtomicU8, AtomicUsize, Ordering};

use ratatui::layout::{Constraint, Layout, Rect};

/// Preview modes for the interactive selector
///
/// Each mode shows a different aspect of the selected row:
/// 1. UnifiedDiff: Committed and working-tree changes in one diff, including untracked files
/// 2. WorkingTree: Staged, unstaged, and untracked changes against HEAD
/// 3. BranchDiff: Committed changes since the comparison base
/// 4. Log: Commit history since diverging from the default branch (git log with merge-base)
/// 5. UpstreamDiff: Diff vs upstream tracking branch (ahead/behind)
/// 6. Summary: LLM-generated branch summary (requires [commit.generation] config)
/// 7. Pr: The selected row's PR/MR, rendered from already-fetched data (no network)
/// 8. Comments: The PR/MR's comment thread (background forge fetch on any row
///    whose branch has an open PR — worktree row or `--prs` row alike)
///
/// A mode whose content is structurally absent for the current row is rendered
/// de-emphasized in the tab bar (see `TabAvailability` / `render_preview_tabs`):
/// tab 5 when the branch has no upstream, tab 6 when summaries are disabled or
/// the branch has nothing to summarize, the unified/working-tree/branch-diff/
/// upstream/summary tabs on a `--prs` row (no local worktree), and the PR-backed tabs 7
/// (pr) and 8 (comments) when the row's branch has no PR. The PR-backed tabs are
/// available together, by the same rule, on every row — `--prs` only decides
/// whether a PR row is listed, not how these tabs behave.
///
/// Loosely aligned with `wt list` columns, though not a perfect match:
/// - Tabs 1–3 decompose all changes into working-tree and committed diffs
/// - Tab 4 shows commits (related to "^↕" counts)
/// - Tab 5 corresponds to "Remote⇅" column
/// - Tab 7 corresponds to the "CI" column's PR/MR
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum PreviewMode {
    UnifiedDiff = 1,
    WorkingTree = 2,
    BranchDiff = 3,
    Log = 4,
    UpstreamDiff = 5,
    Summary = 6,
    Pr = 7,
    Comments = 8,
}

impl PreviewMode {
    pub(super) fn from_u8(n: u8) -> Self {
        match n {
            2 => Self::WorkingTree,
            3 => Self::BranchDiff,
            4 => Self::Log,
            5 => Self::UpstreamDiff,
            6 => Self::Summary,
            7 => Self::Pr,
            8 => Self::Comments,
            _ => Self::UnifiedDiff,
        }
    }

    /// The next tab, wrapping `Comments` → `UnifiedDiff` (tab key).
    pub(super) fn next(self) -> Self {
        Self::from_u8(if self as u8 >= 8 { 1 } else { self as u8 + 1 })
    }

    /// The previous tab, wrapping `UnifiedDiff` → `Comments` (shift-tab key).
    pub(super) fn prev(self) -> Self {
        Self::from_u8(if self as u8 <= 1 { 8 } else { self as u8 - 1 })
    }

    /// Whether this tab is in [`LOCAL_GIT_MODES`].
    pub(super) fn is_local_git(self) -> bool {
        LOCAL_GIT_MODES.contains(&self)
    }
}

/// The five tabs computed from local git alone — the one canonical set both
/// preview producers consume: the orchestrator precomputes exactly these
/// (plus summaries), and the demand worker serves them on a cache miss (see
/// `PreviewDemand`), so the two can't drift. Summary is excluded (an LLM
/// call on tab navigation would be a surprise cost); Pr and Comments
/// render/fetch through their own paths.
pub(super) const LOCAL_GIT_MODES: [PreviewMode; 5] = [
    PreviewMode::UnifiedDiff,
    PreviewMode::WorkingTree,
    PreviewMode::BranchDiff,
    PreviewMode::Log,
    PreviewMode::UpstreamDiff,
];

/// Typical terminal character aspect ratio (width/height).
///
/// Terminal characters are taller than wide - typically around 0.5 (twice as tall as wide).
/// This varies by font, but 0.5 is a reasonable default for monospace fonts.
const CHAR_ASPECT_RATIO: f64 = 0.5;

/// Skim uses this percentage of terminal height.
pub(super) const SKIM_HEIGHT_PERCENT: usize = 90;

/// Lines reserved for skim chrome (header + prompt/margins).
pub(super) const LIST_CHROME_LINES: usize = 4;

/// Minimum preview lines to keep usable even with many items.
pub(super) const MIN_PREVIEW_LINES: usize = 5;

/// Minimum list rows to keep selectable even on a short terminal.
pub(super) const MIN_VISIBLE_ITEMS: usize = 3;

/// Preview width as a percentage of skim's viewport (for Right layout).
///
/// Passed to skim as `right:50%` rather than an absolute column count, so the
/// split follows a terminal resize instead of keeping the startup width.
const PREVIEW_WIDTH_PERCENT: u16 = 50;

/// Columns skim's startup viewport leaves off the right of the terminal.
///
/// A non-fullscreen skim (`height("90%")`) builds its fixed viewport one column
/// narrower than the terminal (`Tui::new_with_height` in skim 5.9's
/// `src/tui/backend.rs`), and both layouts split that viewport, not the
/// terminal. After a resize skim sizes the viewport to the full new width, which
/// is why the live pane width comes from skim (`PreviewContext::width`, via
/// [`PreviewLayout::text_width`]) rather than from this startup arithmetic.
const SKIM_VIEWPORT_RESERVED_COLS: usize = 1;

/// Columns of a Right preview pane taken by its border rather than text.
///
/// skim draws the list/preview separator as the pane's left border, inside the
/// width it reports as `PreviewContext::width`. Render to the full reported
/// width and the last column is dropped — silently, and only on the lines long
/// enough to reach it, which for wrapped prose is whichever line happens to
/// break flush against the edge, so the loss is a missing letter mid-sentence
/// rather than anything that looks like clipping. A Down pane's border is a row,
/// so it spends no columns.
const PREVIEW_BORDER_COLS: usize = 1;

/// Minimum terminal columns for side-by-side (Right) layout.
///
/// Below this width, the list panel in Right layout is too narrow
/// for branch names to be readable. Fall back to Down layout instead.
const MIN_COLS_FOR_RIGHT_LAYOUT: f64 = 80.0;

/// Skim's usable height: the share of the terminal it actually paints
/// (`SkimOptions::height("90%")`).
///
/// The single home for the `SKIM_HEIGHT_PERCENT` conversion. Every site that
/// needs the available row budget — both layout arms in `dimensions_for`, the
/// picker's `num_items_estimate` cap, and the preview half-page scroll — derives
/// it here, so the definition can't drift between them.
///
/// The share is exact from 12 rows up. Below that, skim floors a non-fullscreen
/// viewport at its `--min-height` (default 10, capped by the terminal) —
/// `rect_with_min_height` in skim 5.7.0's `src/tui/backend.rs`, applied from
/// `Skim::init_tui` and inert before 5.7.0 — so skim paints exactly one row more
/// than this returns, scrolling the terminal up to claim it. That row falls to
/// the list: the `down:{height}` band `spec_for` formats is sized against this
/// budget, and on a terminal that short the floors (`MIN_PREVIEW_LINES`,
/// `MIN_VISIBLE_ITEMS`, the half-page scroll's own) are already what bind.
pub(super) fn available_height(term_height: usize) -> usize {
    term_height * SKIM_HEIGHT_PERCENT / 100
}

/// Maximum list rows the Down layout shows before scrolling.
///
/// The list may claim up to half of skim's area (`available / 2`); the preview
/// keeps the other half, so visible rows scale with terminal height instead of a
/// fixed ceiling. Integer division truncates the list's half toward the preview —
/// a deliberate preview-favoring tie-break. Floored at `MIN_VISIBLE_ITEMS` so the
/// cap stays usable on a short terminal; on a terminal too short to fit both this
/// floor and `MIN_PREVIEW_LINES`, `dimensions_for` lets the preview floor win and
/// skim clamps the remainder. The single source of truth for the cap: both
/// `dimensions_for` and the picker's `num_items_estimate` short-circuit gate on it,
/// applying one formula at both sites.
pub(super) fn max_visible_items(available: usize) -> usize {
    let rows = (available / 2).saturating_sub(LIST_CHROME_LINES);
    rows.max(MIN_VISIBLE_ITEMS)
}

/// Preview layout orientation for the interactive selector
///
/// Preview window position, selected from the terminal dimensions read once at startup
///
/// - Right: Preview on the right side (50% width) - better for wide terminals
/// - Down: Preview below the list - better for tall/vertical monitors
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum PreviewLayout {
    #[default]
    Right,
    Down,
}

impl PreviewLayout {
    /// Determine the layout for the given terminal dimensions (cols × rows).
    ///
    /// Terminal dimensions are in characters, not pixels. Since characters are
    /// typically twice as tall as wide (~0.5 aspect ratio), we correct for this
    /// when calculating the effective aspect ratio.
    ///
    /// Example: 180 cols × 136 rows
    /// - Raw ratio: 180/136 = 1.32 (appears landscape)
    /// - Effective: 1.32 × 0.5 = 0.66 (actually portrait!)
    ///
    /// Returns Down for portrait (effective ratio < 1.0), Right for landscape.
    /// Also returns Down when the terminal is too narrow for side-by-side layout,
    /// even if the aspect ratio suggests landscape (e.g. 60×24 on a phone).
    ///
    /// The terminal is read once in `handle_picker`; both layout detection here
    /// and the preview sizing below are threaded that single snapshot.
    pub(super) fn for_dimensions(cols: f64, rows: f64) -> Self {
        // Too narrow for side-by-side — branch names won't fit in half the width
        if cols < MIN_COLS_FOR_RIGHT_LAYOUT {
            return Self::Down;
        }

        // Effective aspect ratio accounting for character shape
        let effective_ratio = (cols / rows) * CHAR_ASPECT_RATIO;

        if effective_ratio < 1.0 {
            Self::Down
        } else {
            Self::Right
        }
    }

    /// Format the skim preview-window spec from already-computed dimensions.
    /// Right asks for a share of the width, so skim re-splits on a resize; Down
    /// positions the preview by height.
    pub(super) fn spec_for(self, (_width, height): (usize, usize)) -> String {
        match self {
            Self::Right => format!("right:{PREVIEW_WIDTH_PERCENT}%"),
            Self::Down => format!("down:{height}"),
        }
    }

    /// The text width of a preview pane skim reports as `pane_cols` wide
    /// (`PreviewContext::width`): what renderers wrap to, and the width the
    /// in-memory preview cache keys on. Right gives up its border column.
    pub(super) fn text_width(self, pane_cols: usize) -> usize {
        pane_cols.saturating_sub(self.border_cols())
    }

    /// Columns of the pane skim reports that its border takes.
    fn border_cols(self) -> usize {
        match self {
            Self::Right => PREVIEW_BORDER_COLS,
            Self::Down => 0,
        }
    }

    /// The width skim gives a `right:50%` pane in a viewport `viewport_cols`
    /// wide, border included. skim splits its area with ratatui
    /// (`[Fill(1), Percentage(50)]`, `size_to_constraint` in skim 5.9's
    /// `src/tui/layout.rs`), so this asks ratatui the same question rather than
    /// re-deriving its rounding.
    fn right_pane_cols(viewport_cols: usize) -> usize {
        let viewport = u16::try_from(viewport_cols).unwrap_or(u16::MAX);
        let [_, pane] = Layout::horizontal([
            Constraint::Fill(1),
            Constraint::Percentage(PREVIEW_WIDTH_PERCENT),
        ])
        .areas(Rect::new(0, 0, viewport, 1));
        usize::from(pane.width)
    }

    /// Compute preview dimensions (width, height) in characters for a terminal
    /// size. Single source of truth for preview sizing — the picker reads the
    /// terminal once and calls this for both the skim preview-window spec (via
    /// `spec_for`) and background pre-computation. Pure, so it's testable
    /// without a live TTY.
    ///
    /// The width is the pane's *text* width at startup, which is what every
    /// renderer wants and what [`Self::text_width`] derives from the width skim
    /// reports for the same pane, so precomputed and on-demand previews share
    /// cache entries.
    ///
    /// Right keeps a fixed 50%/90% split independent of `num_items`. Down lets
    /// the list grow to `max_visible_items(available)` rows (half of skim's
    /// area) and hands the rest to the preview, floored at `MIN_PREVIEW_LINES`
    /// and clamped to never exceed `available`.
    pub(super) fn dimensions_for(
        self,
        term_width: usize,
        term_height: usize,
        num_items: usize,
    ) -> (usize, usize) {
        match self {
            Self::Right => {
                let viewport = term_width.saturating_sub(SKIM_VIEWPORT_RESERVED_COLS);
                let width = self.text_width(Self::right_pane_cols(viewport));
                let height = available_height(term_height);
                (width, height)
            }
            Self::Down => {
                let viewport = term_width.saturating_sub(SKIM_VIEWPORT_RESERVED_COLS);
                let width = self.text_width(viewport);
                let available = available_height(term_height);
                let list_lines = LIST_CHROME_LINES + num_items.min(max_visible_items(available));
                let remaining = available.saturating_sub(list_lines);
                let height = remaining.max(MIN_PREVIEW_LINES).min(available);
                (width, height)
            }
        }
    }
}

/// The active preview tab, shared across the picker session.
///
/// One picker runs per process, so a single process-wide value is the source of
/// truth: `PickerRow::preview` reads it to choose
/// what to render, and the keymap's `Action::Custom` callbacks (installed in
/// `super::install_preview_tab_keybindings`) write it on alt-1…alt-8 / tab /
/// shift-tab, then re-run the preview.
///
/// It lives in memory rather than on disk. Tab switching used to write a digit
/// to a per-process temp file via `echo`/`tr`/`mv` keybind commands, because
/// skim runs keybind commands through a shell and a shell command was the only
/// way to react to a keypress. The native `Action::Custom` path removes that
/// constraint — and with it the file, whose `tr`/`mv` commands skim's Windows
/// shell (cmd.exe) cannot run.
/// `0` means the caller-supplied automatic choice; `1..=8` is an explicit
/// [`PreviewMode`]. Keeping both states in one atomic prevents an impossible
/// "explicit flag + unrelated configured mode" combination.
static PREVIEW_SELECTION: AtomicU8 = AtomicU8::new(0);
/// A Tab keypress is resolved by the selected row when `RunPreview` renders it,
/// because that row already owns the live availability data.
static PENDING_CYCLE: AtomicI8 = AtomicI8::new(0);
/// Border columns inside the pane width skim reports for the session's layout
/// (see [`PreviewLayout::text_width`]). Set once per session by
/// [`PreviewState::new`]; `PickerRow::preview` reads it through
/// [`PreviewStateData::text_width`].
static PANE_BORDER_COLS: AtomicUsize = AtomicUsize::new(PREVIEW_BORDER_COLS);
/// Whether the active picker session draws without colors (under `NO_COLOR` or
/// `CLICOLOR=0`). Reset to `false` by [`PreviewState::new`] and enabled only
/// for interactive sessions where stderr suppresses color.
static COLORLESS: AtomicBool = AtomicBool::new(false);

pub(super) struct PreviewStateData;

impl PreviewStateData {
    /// Active mode for a row. Until the user chooses a tab, local rows open on
    /// the unified diff while forge-only rows open on their PR details. Once a
    /// tab is chosen, that explicit mode stays sticky across row navigation.
    pub(super) fn read_mode_for(default_mode: PreviewMode) -> PreviewMode {
        effective_mode(PREVIEW_SELECTION.load(Ordering::Relaxed), default_mode)
    }

    /// Jump to a specific tab (alt-1…alt-8), making the choice sticky.
    pub(super) fn select_mode(mode: PreviewMode) {
        PREVIEW_SELECTION.store(mode as u8, Ordering::Relaxed);
    }

    pub(super) fn request_cycle(forward: bool) {
        PENDING_CYCLE.store(if forward { 1 } else { -1 }, Ordering::Relaxed);
    }

    pub(super) fn take_cycle_request() -> Option<bool> {
        match PENDING_CYCLE.swap(0, Ordering::Relaxed) {
            1 => Some(true),
            -1 => Some(false),
            _ => None,
        }
    }

    /// The text width of a pane skim reports as `pane_cols` wide, for the
    /// session's layout — [`PreviewLayout::text_width`] without the layout.
    pub(super) fn text_width(pane_cols: usize) -> usize {
        pane_cols.saturating_sub(PANE_BORDER_COLS.load(Ordering::Relaxed))
    }

    pub(super) fn is_colorless() -> bool {
        COLORLESS.load(Ordering::Relaxed)
    }

    pub(super) fn set_colorless(colorless: bool) {
        COLORLESS.store(colorless, Ordering::Relaxed);
    }

    fn reset(layout: PreviewLayout) {
        PANE_BORDER_COLS.store(layout.border_cols(), Ordering::Relaxed);
        PREVIEW_SELECTION.store(0, Ordering::Relaxed);
        PENDING_CYCLE.store(0, Ordering::Relaxed);
        COLORLESS.store(false, Ordering::Relaxed);
    }
}

fn effective_mode(selection: u8, default_mode: PreviewMode) -> PreviewMode {
    match selection {
        0 => default_mode,
        explicit => PreviewMode::from_u8(explicit),
    }
}

/// Per-session preview state: the initial layout (selected once from the
/// terminal size in `handle_picker`). Constructing it also resets
/// [`PreviewStateData`] to automatic mode so local rows open on the unified
/// diff and forge-only rows open on PR details.
pub(super) struct PreviewState {
    pub(super) initial_layout: PreviewLayout,
}

impl PreviewState {
    pub(super) fn new(initial_layout: PreviewLayout) -> Self {
        PreviewStateData::reset(initial_layout);
        Self { initial_layout }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preview_mode_from_u8() {
        assert_eq!(PreviewMode::from_u8(1), PreviewMode::UnifiedDiff);
        assert_eq!(PreviewMode::from_u8(2), PreviewMode::WorkingTree);
        assert_eq!(PreviewMode::from_u8(3), PreviewMode::BranchDiff);
        assert_eq!(PreviewMode::from_u8(4), PreviewMode::Log);
        assert_eq!(PreviewMode::from_u8(5), PreviewMode::UpstreamDiff);
        assert_eq!(PreviewMode::from_u8(6), PreviewMode::Summary);
        assert_eq!(PreviewMode::from_u8(7), PreviewMode::Pr);
        assert_eq!(PreviewMode::from_u8(8), PreviewMode::Comments);
        // Invalid values default to UnifiedDiff
        assert_eq!(PreviewMode::from_u8(0), PreviewMode::UnifiedDiff);
        assert_eq!(PreviewMode::from_u8(99), PreviewMode::UnifiedDiff);
    }

    #[test]
    fn test_automatic_mode_uses_the_rows_default() {
        assert_eq!(
            effective_mode(0, PreviewMode::UnifiedDiff),
            PreviewMode::UnifiedDiff
        );
        assert_eq!(effective_mode(0, PreviewMode::Pr), PreviewMode::Pr);
        assert_eq!(
            effective_mode(PreviewMode::WorkingTree as u8, PreviewMode::Pr),
            PreviewMode::WorkingTree,
            "an explicit choice stays sticky on a forge-only row"
        );
    }

    #[test]
    fn test_preview_layout_spec_for() {
        // Right asks for a share of the width so skim re-splits on a resize;
        // Down positions by height.
        assert_eq!(PreviewLayout::Right.spec_for((40, 21)), "right:50%");
        assert_eq!(PreviewLayout::Down.spec_for((80, 15)), "down:15");
    }

    #[test]
    fn test_preview_width_stops_short_of_the_column_skim_leaves_unpainted() {
        // skim splits a viewport one column narrower than the terminal, and a
        // Right pane's width includes its border column. Renderers get the
        // text width that is left, so a line that fills it survives; rendering
        // one column wider drops the last column, which reads as a wrapped
        // sentence missing a letter. 120 columns: a 119-column viewport splits
        // 60 | 59, and the 59-column pane holds 58 columns of text.
        for (term_width, right_text) in [(80usize, 38), (120, 58), (139, 68), (200, 98)] {
            let (text_width, _) = PreviewLayout::Right.dimensions_for(term_width, 40, 10);
            assert_eq!(text_width, right_text, "Right text width at {term_width}");

            let (down_width, _) = PreviewLayout::Down.dimensions_for(term_width, 40, 10);
            assert_eq!(
                down_width,
                term_width - 1,
                "Down text width at {term_width}"
            );
        }
    }

    #[test]
    fn test_text_width_matches_startup_dimensions() {
        // `preview()` derives its width from the pane skim reports; at startup
        // that must equal the precompute width, or the two producers would
        // fill different cache keys. 120 columns: skim reports a 59-column
        // Right pane and a 119-column Down pane.
        assert_eq!(
            PreviewLayout::Right.text_width(59),
            PreviewLayout::Right.dimensions_for(120, 40, 10).0
        );
        assert_eq!(
            PreviewLayout::Down.text_width(119),
            PreviewLayout::Down.dimensions_for(120, 40, 10).0
        );
        assert_eq!(PreviewLayout::Right.text_width(0), 0);
    }

    #[test]
    fn test_available_height_is_skim_height_percent() {
        // The single home for skim's 90%-of-terminal conversion.
        assert_eq!(available_height(0), 0);
        assert_eq!(available_height(24), 21); // 24 * 90 / 100
        assert_eq!(available_height(50), 45);
        assert_eq!(available_height(100), 90);
    }

    #[test]
    fn test_max_visible_items_scales_with_height() {
        // available -> cap. The list claims half of skim's area minus chrome,
        // floored at MIN_VISIBLE_ITEMS(3). The floor binds until available/2
        // exceeds chrome by 3 (available >= 14); above that the cap grows
        // linearly with the terminal instead of the former fixed 12.
        let cases = [
            (0, 3),
            (8, 3),    // 4 - 4 = 0 -> floor
            (12, 3),   // 6 - 4 = 2 -> floor
            (14, 3),   // 7 - 4 = 3 -> floor boundary
            (16, 4),   // 8 - 4 = 4 -> floor releases
            (24, 8),   // 12 - 4
            (28, 10),  // 14 - 4
            (36, 14),  // 18 - 4
            (72, 32),  // 36 - 4
            (100, 46), // 50 - 4
            (216, 104),
        ];
        for (available, expected) in cases {
            assert_eq!(
                max_visible_items(available),
                expected,
                "max_visible_items({available})"
            );
        }
    }

    #[test]
    fn test_down_preview_dimensions_scenarios() {
        // (term_height, num_items) -> preview lines, for the balanced 50/50
        // split. Width is irrelevant to the Down height, so pass a fixed 80.
        // Mirrors the design's scenario grid: visible rows scale with height
        // (h=80/n=30 -> 30 rows, h=120/n=100 -> 50 rows) while the preview
        // keeps ~half and never collapses to its floor on a roomy terminal.
        let cases = [
            (20, 3, 11),
            (20, 12, 9),
            (20, 30, 9),
            (20, 100, 9),
            (24, 3, 14),
            (24, 12, 11),
            (24, 30, 11),
            (24, 100, 11),
            (40, 3, 29),
            (40, 12, 20),
            (40, 30, 18),
            (40, 100, 18),
            (50, 3, 38),
            (50, 12, 29),
            (50, 30, 23),
            (50, 100, 23),
            (80, 3, 65),
            (80, 12, 56),
            (80, 30, 38),
            (80, 100, 36),
            (120, 3, 101),
            (120, 12, 92),
            (120, 30, 74),
            (120, 100, 54),
        ];
        for (term_height, num_items, expected_preview) in cases {
            let (width, preview) = PreviewLayout::Down.dimensions_for(80, term_height, num_items);
            assert_eq!(
                width, 79,
                "Down width is the terminal less the column skim leaves unpainted"
            );
            assert_eq!(
                preview, expected_preview,
                "Down preview height for {term_height}h x {num_items} items"
            );
            // The list region is whatever skim has left after the preview.
            // It must hold the chrome plus exactly the visible rows we sized
            // for, never more than there are items, and never overflow skim.
            let available = term_height * SKIM_HEIGHT_PERCENT / 100;
            assert!(preview <= available, "preview must fit skim's area");
            let list_region = available - preview;
            let visible = list_region.saturating_sub(LIST_CHROME_LINES);
            assert!(visible <= num_items, "never show more rows than items");
        }
    }

    #[test]
    fn test_down_preview_no_phantom_rows_when_empty() {
        // With no worktrees yet, the list reserves only its chrome — the
        // MIN_VISIBLE_ITEMS floor must not invent rows that don't exist.
        let term_height = 50;
        let available = term_height * SKIM_HEIGHT_PERCENT / 100;
        let (_, preview) = PreviewLayout::Down.dimensions_for(80, term_height, 0);
        assert_eq!(available - preview, LIST_CHROME_LINES);
    }

    #[test]
    fn test_down_preview_dimensions_never_panic_on_tiny_terminals() {
        // Saturating math must hold for degenerate terminals and absurd item
        // counts: the preview band always fits within skim's area.
        for term_height in [0, 1, 2, 3, 8, 10, 12, 14] {
            for num_items in [0, 1, 1000] {
                let available = term_height * SKIM_HEIGHT_PERCENT / 100;
                let (_, preview) = PreviewLayout::Down.dimensions_for(80, term_height, num_items);
                assert!(
                    preview <= available,
                    "preview {preview} exceeds available {available} at {term_height}h"
                );
            }
        }
    }

    #[test]
    fn test_down_preview_saturates_at_cap() {
        // The picker's num_items_estimate short-circuit stops counting at
        // max_visible_items(available). This is sound only if any item count
        // at or above the cap yields the same preview spec as the cap itself.
        for term_height in [24, 40, 80, 120] {
            let available = term_height * SKIM_HEIGHT_PERCENT / 100;
            let cap = max_visible_items(available);
            let at_cap = PreviewLayout::Down.dimensions_for(80, term_height, cap);
            assert_eq!(
                at_cap,
                PreviewLayout::Down.dimensions_for(80, term_height, cap + 1),
                "cap+1 must match cap at {term_height}h"
            );
            assert_eq!(
                at_cap,
                PreviewLayout::Down.dimensions_for(80, term_height, 100_000),
                "a huge count must match cap at {term_height}h"
            );
        }
    }

    #[test]
    fn test_preview_mode_rotation() {
        // tab cycles forward through all eight tabs and wraps; shift-tab is the
        // exact inverse. These drive the tab / shift-tab keybindings.
        let forward: Vec<PreviewMode> =
            std::iter::successors(Some(PreviewMode::UnifiedDiff), |m| {
                let next = m.next();
                (next != PreviewMode::UnifiedDiff).then_some(next)
            })
            .collect();
        assert_eq!(
            forward,
            vec![
                PreviewMode::UnifiedDiff,
                PreviewMode::WorkingTree,
                PreviewMode::BranchDiff,
                PreviewMode::Log,
                PreviewMode::UpstreamDiff,
                PreviewMode::Summary,
                PreviewMode::Pr,
                PreviewMode::Comments,
            ]
        );
        assert_eq!(PreviewMode::Comments.next(), PreviewMode::UnifiedDiff);
        assert_eq!(PreviewMode::UnifiedDiff.prev(), PreviewMode::Comments);
        for mode in forward {
            assert_eq!(mode.next().prev(), mode);
        }
    }

    #[test]
    fn test_layout_for_dimensions_wide_terminal() {
        // Standard wide terminal: landscape aspect ratio → Right
        assert_eq!(
            PreviewLayout::for_dimensions(120.0, 40.0),
            PreviewLayout::Right
        );
    }

    #[test]
    fn test_layout_for_dimensions_portrait_terminal() {
        // Tall terminal: portrait aspect ratio → Down
        // 180/136 * 0.5 = 0.66 < 1.0
        assert_eq!(
            PreviewLayout::for_dimensions(180.0, 136.0),
            PreviewLayout::Down
        );
    }

    #[test]
    fn test_layout_for_dimensions_narrow_terminal_forces_down() {
        // Narrow terminal (e.g. phone): landscape ratio but too few columns for
        // side-by-side layout — branch names would be hidden in half-width list.
        // 60/24 * 0.5 = 1.25 (landscape ratio), but 60 cols < 80 minimum → Down
        assert_eq!(
            PreviewLayout::for_dimensions(60.0, 24.0),
            PreviewLayout::Down
        );

        // Even narrower
        assert_eq!(
            PreviewLayout::for_dimensions(40.0, 20.0),
            PreviewLayout::Down
        );
    }

    #[test]
    fn test_layout_for_dimensions_boundary() {
        // Exactly at the minimum → Right (if aspect ratio allows)
        assert_eq!(
            PreviewLayout::for_dimensions(80.0, 24.0),
            PreviewLayout::Right
        );

        // Just below → Down
        assert_eq!(
            PreviewLayout::for_dimensions(79.0, 24.0),
            PreviewLayout::Down
        );
    }
}
