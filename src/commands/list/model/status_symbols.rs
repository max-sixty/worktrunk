//! Status symbol types and per-symbol atomic rendering rules.
//!
//! # Goal
//!
//! Each symbol in the Status column is computed and rendered independently.
//! A symbol only appears once we have the data needed to compute **that
//! specific symbol**. Symbols whose inputs have not arrived render as a
//! position-level loading / timeout placeholder, and stay that way if the
//! drain deadline fires before the data lands.
//!
//! The core rule is: **each position is atomic in its own inputs**. The cell
//! as a whole is never atomic — parts that are ready render; parts that are
//! not render `·`.
//!
//! # Positions
//!
//! The Status column has seven rendered positions (see [`PositionMask`]).
//! They render left-to-right and are independently gated:
//!
//! | # | Name                | Symbols              | Answers                               |
//! |---|---------------------|----------------------|---------------------------------------|
//! | 0 | `STAGED`            | `+`                  | Are there staged changes?             |
//! | 1 | `MODIFIED`          | `!`                  | Are there unstaged modifications?     |
//! | 2 | `UNTRACKED`         | `?`                  | Are there untracked files?            |
//! | 3 | `WORKTREE_STATE`    | `✘ ↻ ⊟ ⊞ ⊘ ⚐ /`    | Operation / worktree attribute        |
//! | 4 | `MAIN_STATE`        | `^ ∅ _ ⊂ ✗ – ↕ ↑ ↓`  | Relationship to the default branch    |
//! | 5 | `UPSTREAM_DIVERGENCE` | \| ⇅ ⇡ ⇣           | Relationship to the tracked remote    |
//! | 6 | `USER_MARKER`       | emoji / text         | User-defined annotation               |
//!
//! Positions 0–2 are three visual slots but **one logical decision** — they
//! all come from `data.working_tree_status` and resolve together. Each of
//! positions 3, 4, 5, 6 is an independent logical decision with its own
//! input set. There are effectively **five independent gates** on the Status
//! cell.
//!
//! # Gate 1: Working tree flags (positions 0–2)
//!
//! **Renders:** any combination of `+`, `!`, `?` (plus `»` / `✘` for renamed
//! / deleted when used).
//!
//! **Inputs:** `data.working_tree_status` — produced by the `WorkingTreeDiff`
//! task. Branches have no working tree data; the gate resolves them directly.
//!
//! **Rule:**
//! - `Some(_)` → render the flags it contains. A clean tree leaves all three
//!   positions blank.
//! - `None` → the lead position (`STAGED`) renders the `·` placeholder; the
//!   other two positions render blank. The gate is one logical decision, so
//!   one `·` represents it — matching the visual weight of the
//!   single-position gates 2–5.
//!
//! Branches resolve the gate to a clean status directly (the
//! `ItemKind::Branch` arm of `try_gate_working_tree`), and prunable worktrees
//! get fully resolved status symbols from `seed_prunable_item`, so their
//! positions render blank, not `·`.
//!
//! # Gate 2: Worktree state (position 3)
//!
//! **Renders:** at most one of `✘ ↻ ⊟ ⊞ ⊘ ⚐ /`, priority
//! `✘ > ↻ > ⊟ > ⊞ > ⊘ > ⚐ > /`. The operation family (`✘↻`) comes from live
//! task data; the attribute family (`⊟⊞⊘⚐/`) is metadata, always known.
//! `⚐` covers both irregular-mapping states — a duplicated branch outranks
//! an off-template path, and the JSON `worktree.state` names which.
//!
//! **Inputs:** `data.has_conflicts`, `data.git_operation`, plus metadata
//! (`locked`, `prunable`, `has_branch`, `duplicate_branch`,
//! `branch_worktree_mismatch`, `ItemKind::Branch`).
//!
//! **Rule — short-circuit on priority:** a higher-priority signal, once known
//! to be positive, resolves the gate immediately without waiting for
//! lower-priority signals. Formally, render as soon as we can identify which
//! row of the priority table is the answer:
//!
//! 1. `has_conflicts == Some(true)` → `✘`.
//! 2. `has_conflicts == Some(false)` and `git_operation == Some(Some(_))` →
//!    `↻`, whichever operation it is.
//! 3. `has_conflicts == Some(false)` and `git_operation == Some(None)` and
//!    metadata says prunable → `⊟`.
//! 4. …continuing down through `⊞`, `⊘`, `⚐`, `/`, nothing.
//!
//! Until both `has_conflicts` and `git_operation` are known, we cannot rule
//! out `✘/↻`, so the position renders `·` even if metadata would otherwise
//! produce `⊟` or `⊞`.
//!
//! **Exception — items with no working tree:** branches resolve the
//! operation family to none directly (the `ItemKind::Branch` arm of
//! `try_gate_operation_state`), and prunable worktrees get
//! `operation_state = Some(OperationState::None)` from `seed_prunable_item`,
//! so the operation family is ruled out immediately and metadata wins.
//!
//! # Gate 3: Main state (position 4)
//!
//! **Renders:** at most one of `^ ∅ _ ⊂ ✗ – ↕ ↑ ↓`. Priority:
//! `IsMain > Orphan > Empty(_) > Integrated(⊂) > WouldConflict(✗) >
//! SameCommitDirty(–) > Diverged(↕) > Ahead(↑) > Behind(↓) > None`.
//!
//! **Inputs:**
//! - `is_main` (metadata)
//! - `is_orphan` (from `AheadBehind`)
//! - Integration signals: `is_ancestor`, `committed_trees_match`,
//!   `has_file_changes`, `would_merge_add`, `is_patch_id_match`
//! - `has_merge_tree_conflicts` (from `MergeTreeConflicts`)
//! - `has_working_tree_conflicts` (from `WorkingTreeConflicts`)
//! - `counts` (from `AheadBehind`)
//! - `working_tree_diff` + `working_tree_status` (used for `is_clean`, which
//!   distinguishes `Empty(_)` from `SameCommitDirty(–)` and gates `✗`)
//!
//! **Rule — short-circuit on priority (same pattern as gate 2):** render as
//! soon as the priority-winning signal can be identified.
//!
//! 1. `is_main == true` (metadata) → `^`. Always immediate for the main
//!    worktree, regardless of any other field.
//! 2. `is_orphan == Some(true)` → orphan display.
//! 3. Integration (`⊂`/`_`): once `is_clean` is known, the integration
//!    signals can fire `Empty(_)` (same commit, clean) or `Integrated(⊂)`
//!    (content already in the default branch). This is fire-or-continue —
//!    a not-yet-integrated branch falls through without waiting, so the gate
//!    can still upgrade an `↑` to `⊂` on a later pass.
//! 4. `✗` (WouldConflict): `has_working_tree_conflicts == Some(Some(true))`
//!    (dirty-tree probe is authoritative) or `has_merge_tree_conflicts ==
//!    Some(true)` → `✗`, but only once the integration verdict is final and
//!    negative (`integration_resolved`). While integration is still pending,
//!    a detected conflict holds at `·` rather than flashing `✗` for a branch
//!    that may settle to `⊂`. See
//!    [`tier_would_conflict`](super::state::tier_would_conflict).
//! 5. Otherwise fall through to `–/↕/↑/↓/None` from `counts` + `is_clean`.
//!
//! **Exception — unborn items (HEAD is the null OID):** all commit-dependent
//! tasks are skipped at spawn time. Their fields are seeded with "no commits"
//! sentinels (`counts = (0, 0)`, `is_orphan = false`, integration signals
//! conservatively false, `has_merge_tree_conflicts = false`). With those
//! seeded, gate 3 resolves to `None` for unborn non-main items and the row
//! still renders.
//!
//! **Exception — tasks the column plan skips:** fields for
//! deliberately-skipped tasks are seeded at spawn time with conservative
//! defaults. Items with skipped integration tasks can render a less-specific
//! main-state symbol (e.g., `↕` instead of `⊂`).
//!
//! # Gate 4: Upstream divergence (position 5)
//!
//! **Renders:** at most one of `| ⇅ ⇡ ⇣`.
//!
//! **Inputs:** `upstream` (from `Upstream`).
//!
//! **Rule:**
//! - `Some(status)` with `status.active()` returning `None` → nothing (no
//!   upstream configured).
//! - `Some(status)` with `status.active()` returning `Some(active)` → render
//!   the divergence glyph from `active.ahead/behind`.
//! - `None` → `·`.
//!
//! **Exception — unborn:** `Upstream` is a `COMMIT_TASK` and is skipped for
//! unborn items. `upstream` is seeded to "no upstream" at spawn time so
//! gate 4 renders blank for unborn rows, not `·`.
//!
//! # Gate 5: User marker (position 6)
//!
//! **Renders:** whatever the user's marker lookup produced.
//!
//! **Inputs:** `user_marker` (from `UserMarker`).
//!
//! **Rule:**
//! - `Some(Some(s))` → render `s`.
//! - `Some(None)` → nothing (no marker for this item).
//! - `None` → `·`.
//!
//! # Rendering `·` at the position level
//!
//! `·` is a position-level placeholder emitted by the render function for
//! each gate that hasn't resolved yet. It takes the full allocated width of
//! its position so table alignment is preserved across rows.
//!
//! An in-progress cell might look like:
//!
//! ```text
//! +!  · ↕ | ·     ← staged + modified known; worktree state + user marker still loading
//! ·   · ^ | ·     ← main worktree known from metadata; other gates still loading
//!     ^ | 💬      ← everything resolved: main worktree, in sync, user marker
//! ```
//!
//! TODO: loading and post-deadline timeout both render as the same dim `·`
//! today. The original design distinguished them (`⋯` vs `·`) but `⋯` was
//! too loud for a tight Status column where most cells are in one state or
//! the other at any given render. Pick a subtle second glyph — e.g., a
//! single-dot braille or an en-dash — once the two can be evaluated
//! side-by-side in real tables. See `PLACEHOLDER` in `render.rs`.
//!
//! # Timeout behavior
//!
//! When the drain deadline fires (`[list].timeout-ms`):
//!
//! 1. Each position's last-known state is displayed: resolved positions show
//!    their symbol; unresolved positions show `·`.
//! 2. The `·` is the whole signal — budget truncation is deliberate, so it
//!    goes unreported, and nothing maps a `·` in position X back to the
//!    `TaskKind` that didn't finish. (A task whose own git command times out
//!    is a separate path: it reaches the summary footer as one of "N tasks
//!    timed out", a count that likewise doesn't name the task.)
//! 3. JSON output omits fields that correspond to unresolved gates
//!    (`working_tree`, `main_state`, `operation_state`, `upstream_divergence`,
//!    etc.) so machine consumers can distinguish "loading / timeout" from
//!    "loaded with no symbol."
//!
//! # Error handling
//!
//! A task that errors counts as "result received, carrying no information."
//! The affected field remains `None` and its gate renders `·`. There is **no
//! conservative-defaults fallback** for errored status-feeder tasks — a
//! failed `WorkingTreeDiff` shows `·` in positions 0–2 and 3, not a
//! fabricated clean state. The error itself is still captured and shown in
//! the post-render diagnostic section.
//!
//! # Data model
//!
//! Each gate's output is an `Option` inside [`StatusSymbols`]. `None` means
//! loading / unresolved; `Some(default)` means resolved with nothing to
//! display; `Some(value)` means resolved with a symbol.
//!
//! ```text
//! pub struct StatusSymbols {
//!     working_tree: Option<WorkingTreeStatus>,          // positions 0–2 (one decision)
//!     operation_state: Option<OperationState>,          // position 3 (operation family)
//!     worktree_state: Option<WorktreeState>,            // position 3 (metadata family)
//!     main_state: Option<MainState>,                    // position 4
//!     upstream_divergence: Option<Divergence>,          // position 5
//!     user_marker: Option<Option<String>>,              // position 6
//! }
//! ```
//!
//! `item.status_symbols` starts as `StatusSymbols::default()` — every gate
//! starts as `None` → `·`. Per-gate resolution
//! populates individual fields as task results arrive.
//!
//! `refresh_status_symbols` is called after every drain tick: it tries each
//! gate independently and sets any fields whose inputs are now ready. It is
//! idempotent — a gate, once resolved, is never un-resolved.
//!
//! # Non-goals
//!
//! - **Animated `·`.** Out of scope.
//! - **Partial rendering within a gate.** Gate 2 does not render `⊟` just
//!   because prunable metadata says so — it waits until the operation family
//!   can be ruled out. Atomicity *within* a gate is preserved; only *between*
//!   gates are decisions independent.
//! - **Retrying timed-out or errored tasks.** Separate concern.
//! - **Tuning picker budgets or task skip lists.** This spec only defines
//!   what happens when data does or does not arrive in time.

use super::state::{Divergence, MainState, OperationState, WorktreeState};

/// Per-position character widths for the Status column, used to pad each
/// position so symbols line up vertically across rows.
///
/// The widths are fixed, not measured: [`FULL`](Self::FULL) is the only mask
/// anything constructs. The Status column's geometry is chosen at skeleton
/// time, before any task result exists, and progressive and final renders have
/// to agree on it — a mask narrowed to the positions that happen to carry data
/// would shift columns as results arrived. So every render allocates every
/// position, and [`total_width`](Self::total_width) is what the layout budgets
/// for the cell.
///
/// No `Default`: an all-zero mask would silently collapse the cell to nothing,
/// and there is no caller that wants one.
#[derive(Debug, Clone, Copy)]
pub struct PositionMask {
    /// Character width allocated to each position: [0, 1, 2, 3, 4, 5, 6]
    widths: [usize; 7],
}

impl PositionMask {
    // Render order indices (0-6) - symbols appear in this order left-to-right
    // Working tree split into 3 fixed positions for vertical alignment
    pub(crate) const STAGED: usize = 0; // + (staged changes)
    pub(crate) const MODIFIED: usize = 1; // ! (modified files)
    pub(crate) const UNTRACKED: usize = 2; // ? (untracked files)
    pub(crate) const WORKTREE_STATE: usize = 3; // Worktree: ✘↻/⚐⊘⊟⊞
    pub(crate) const MAIN_STATE: usize = 4; // Main relationship: ^∅_⊂✗–↕↑↓
    pub(crate) const UPSTREAM_DIVERGENCE: usize = 5; // Remote: |⇅⇡⇣
    pub(crate) const USER_MARKER: usize = 6;

    /// Full mask with all positions enabled (for JSON output and progressive rendering)
    /// Allocates realistic widths based on common symbol sizes to ensure proper grid alignment
    pub const FULL: Self = Self {
        widths: [
            1, // STAGED: + (1 char)
            1, // MODIFIED: ! (1 char)
            1, // UNTRACKED: ? (1 char)
            1, // WORKTREE_STATE: ✘↻/⊟⊞⊘⚐ (1 char, priority: conflicts > in-progress operation > prunable > locked > detached > duplicate_branch > branch_worktree_mismatch > branch)
            1, // MAIN_STATE: ^∅_⊂✗–↕↑↓ (1 char, priority: is_main > orphan > empty > integrated > would_conflict > same_commit > diverged > ahead > behind)
            1, // UPSTREAM_DIVERGENCE: |⇡⇣⇅ (1 char)
            2, // USER_MARKER: single emoji or two chars (allocate 2)
        ],
    };

    /// Get the allocated width for a position
    pub(crate) fn width(&self, pos: usize) -> usize {
        self.widths[pos]
    }

    /// Total characters this mask renders — the sum of every position's
    /// allocated width.
    ///
    /// The layout budgets the Status column from `FULL.total_width()` rather
    /// than a literal, so widening a position here can't leave the column one
    /// character short of what [`StatusSymbols::render_with_mask`] emits.
    pub(crate) fn total_width(&self) -> usize {
        self.widths.iter().sum()
    }
}

/// Working tree changes as structured booleans
///
/// This is the canonical internal representation. Display strings are derived from this.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkingTreeStatus {
    pub staged: bool,
    pub modified: bool,
    pub untracked: bool,
    pub renamed: bool,
    pub deleted: bool,
}

impl WorkingTreeStatus {
    /// Create from git status parsing results
    pub fn new(
        staged: bool,
        modified: bool,
        untracked: bool,
        renamed: bool,
        deleted: bool,
    ) -> Self {
        Self {
            staged,
            modified,
            untracked,
            renamed,
            deleted,
        }
    }

    /// Returns true if any changes are present
    pub fn is_dirty(&self) -> bool {
        self.staged || self.modified || self.untracked || self.renamed || self.deleted
    }

    /// Format as display string for JSON serialization and raw output (e.g., "+!?").
    ///
    /// For styled terminal rendering, use `StatusSymbols::render_with_mask()` instead.
    pub fn to_symbols(self) -> String {
        let mut s = String::with_capacity(5);
        if self.staged {
            s.push('+');
        }
        if self.modified {
            s.push('!');
        }
        if self.untracked {
            s.push('?');
        }
        if self.renamed {
            s.push('»');
        }
        if self.deleted {
            s.push('✘');
        }
        s
    }
}

/// Structured status symbols for aligned rendering
///
/// Symbols are categorized to enable vertical alignment in table output.
/// Display order (left to right):
/// - Working tree: +, !, ? (staged, modified, untracked - NOT mutually exclusive)
/// - Worktree state: ✘, ↻, /, ⚐, ⊘, ⊟, ⊞ (operations + location)
/// - Main state: ^, ✗, _, –, ⊂, ∅, ↕, ↑, ↓ (relationship to default branch - solid vertical arrows)
/// - Upstream divergence: |, ⇅, ⇡, ⇣ (relationship to remote - dashed vertical arrows)
/// - User marker: custom labels, emoji
///
/// ## Mutual Exclusivity
///
/// **Worktree state (operations take priority over location):**
/// Priority: ✘ > ↻ > ⊟ > ⊞ > ⊘ > ⚐ > /
/// - ✘: Actual conflicts (must resolve)
/// - ↻: A git operation is in progress (rebase, merge, cherry-pick, revert, bisect)
/// - ⊟: Prunable (directory or its `.git` gone)
/// - ⊞: Locked worktree
/// - ⊘: Detached HEAD — the worktree is on a commit, not a branch
/// - ⚐: Irregular branch ⇔ worktree mapping — the branch is checked out in
///   more than one worktree, or the path is off-template (informational, dim)
/// - /: Branch without worktree
///
/// **Main state (single position with priority):**
/// Priority: ^ > ∅ > _ > ⊂ > ✗ > – > ↕ > ↑ > ↓
/// - ^: This IS the main worktree
/// - ∅: Orphan — no common ancestor with the default branch
/// - _: Same commit as default branch, clean working tree (removable)
/// - ⊂: Content integrated (removable)
/// - ✗: Would conflict if merged to default branch, and NOT already integrated
/// - –: Same commit as default branch, uncommitted changes (NOT removable)
/// - ↕: Diverged from default branch
/// - ↑: Ahead of default branch
/// - ↓: Behind default branch
///
/// **Upstream divergence (enforced by type system):**
/// - |: In sync with remote
/// - ⇅: Diverged from remote
/// - ⇡: Ahead of remote
/// - ⇣: Behind remote
///
/// **NOT mutually exclusive (can co-occur):**
/// - Working tree symbols (+!?): Can have multiple types of changes
#[derive(Debug, Clone, Default)]
pub struct StatusSymbols {
    /// Gate 3 output (position 4). `None` = loading; `Some(MainState::None)`
    /// = resolved to nothing. Priority: IsMain (^) > Orphan (∅) > Empty (_) >
    /// Integrated (⊂) > WouldConflict (✗) > SameCommit (–) > Diverged (↕) >
    /// Ahead (↑) > Behind (↓). (Canonical order: see `MainState` in `state.rs`.)
    pub(crate) main_state: Option<MainState>,

    /// Gate 2 output — operation family (position 3). `None` = loading (we
    /// can't rule out `✘↻`); `Some(OperationState::None)` = resolved to
    /// nothing (fall through to `worktree_state`).
    pub(crate) operation_state: Option<OperationState>,

    /// Gate 2 output — metadata family (position 3). `None` = not yet
    /// inspected; `Some(WorktreeState::None)` = normal worktree, no
    /// location/attribute to display. Populated synchronously from
    /// `WorktreeData` metadata at refresh entry, so in practice this is
    /// `Some` whenever `refresh_status_symbols` has been called at least
    /// once.
    pub(crate) worktree_state: Option<WorktreeState>,

    /// Gate 4 output (position 5). `None` = loading; `Some(Divergence::None)`
    /// = resolved to nothing (in sync or no upstream).
    pub(crate) upstream_divergence: Option<Divergence>,

    /// Gate 1 output (positions 0-2). `None` = loading; `Some(default)` =
    /// resolved clean; `Some(dirty)` = one or more flags set.
    pub(crate) working_tree: Option<WorkingTreeStatus>,

    /// Gate 5 output (position 6). Outer `None` = loading; `Some(None)` =
    /// resolved, no marker configured; `Some(Some(s))` = marker `s`.
    pub(crate) user_marker: Option<Option<String>>,
}

impl StatusSymbols {
    /// Render symbols with selective alignment based on position mask.
    ///
    /// Each position renders according to its [`SlotState`]:
    /// - `Loading` → `placeholder` padded to the slot width (dimmed).
    ///   Both normal and stale rows pass `·` today — see `PLACEHOLDER`.
    /// - `Empty` → whitespace padded to the slot width.
    /// - `Visible(s)` → styled content padded to the slot width.
    ///
    /// CRITICAL: Always use [`PositionMask::FULL`] for consistent spacing
    /// between progressive and final rendering. The mask gives each position
    /// its allocated width, and the cell the layout budgeted is
    /// [`PositionMask::total_width`].
    pub fn render_with_mask(&self, mask: &PositionMask, placeholder: &str) -> String {
        use anstyle::Style;
        use worktrunk::styling::StyledLine;

        let mut result = String::with_capacity(64);

        for (pos, slot) in self.symbols() {
            let allocated_width = mask.width(pos);

            match slot {
                SlotState::Visible(content) => {
                    let mut segment = StyledLine::new();
                    segment.push_raw(content.styled());
                    segment.pad_to(allocated_width);
                    result.push_str(&segment.render());
                }
                SlotState::Loading => {
                    // Emit the placeholder glyph (dimmed) padded to the
                    // slot's allocated width. Unlike `Empty`, this
                    // represents "gate has not resolved" — the user
                    // should see a visible marker, not blank space.
                    let mut segment = StyledLine::new();
                    segment.push_styled(placeholder.to_string(), Style::new().dimmed());
                    segment.pad_to(allocated_width);
                    result.push_str(&segment.render());
                }
                SlotState::Empty => {
                    // Fill with spaces for alignment.
                    for _ in 0..allocated_width {
                        result.push(' ');
                    }
                }
            }
        }

        result
    }

    /// Render status symbols in compact form for statusline (no grid alignment).
    ///
    /// Uses the same styled symbols as `render_with_mask()`, just without padding.
    pub fn format_compact(&self) -> String {
        self.symbols()
            .into_iter()
            .filter_map(|(_, slot)| match slot {
                SlotState::Visible(s) => Some(s.styled()),
                // Loading and Empty contribute nothing to the compact form —
                // the statusline has no column alignment, so unresolved gates
                // are just omitted.
                SlotState::Loading | SlotState::Empty => None,
            })
            .collect()
    }

    /// Raw JSON symbols in the same gate order as terminal output.
    ///
    /// Unresolved gates are omitted. Working-tree rename/delete glyphs and
    /// user marker text retain their raw JSON representation.
    pub(crate) fn format_raw(&self) -> String {
        let mut raw = self
            .working_tree
            .map_or_else(String::new, WorkingTreeStatus::to_symbols);
        for (_, slot) in self.symbols().into_iter().skip(3) {
            if let SlotState::Visible(symbol) = slot {
                raw.push_str(&symbol.raw());
            }
        }
        raw
    }

    /// Attention flag and complete glyph-and-label pair for each resolved built-in slot.
    pub(crate) fn explanations(&self) -> impl Iterator<Item = (bool, String)> {
        self.symbols().into_iter().filter_map(|(_, slot)| {
            let SlotState::Visible(symbol) = slot else {
                return None;
            };
            symbol
                .label()
                .map(|label| (symbol.is_attention(), format!("{} {label}", symbol.raw())))
        })
    }

    /// Build symbols in Status-column order with shared gate selection.
    ///
    /// Returns one [`SlotState`] per position. The renderer uses this to
    /// emit three kinds of cell content: `Loading` slots are rendered as the
    /// position-level placeholder (`·`), `Empty` slots as allocated
    /// whitespace, and `Visible` slots as styled symbols.
    ///
    /// Order: working_tree (0-2) → worktree state (3) → main state (4) →
    /// upstream divergence (5) → user marker (6).
    ///
    /// Styling follows semantic meaning:
    /// - Cyan: Working tree changes (activity indicator)
    /// - Red: Conflicts (blocking problems)
    /// - Yellow: Git operations, would_conflict, locked/prunable (states needing attention)
    /// - Dimmed: Main state symbols, divergence arrows, branch indicator (informational)
    fn symbols(&self) -> [(usize, SlotState<'_>); 7] {
        use StatusSymbol::*;

        let (staged, modified, untracked) = match self.working_tree {
            Some(wt) => {
                let flag = |present, symbol| {
                    if present {
                        SlotState::Visible(symbol)
                    } else {
                        SlotState::Empty
                    }
                };
                (
                    flag(wt.staged, Staged),
                    flag(wt.modified, Modified),
                    flag(wt.untracked, Untracked),
                )
            }
            None => (SlotState::Loading, SlotState::Empty, SlotState::Empty),
        };

        // An unresolved operation can still outrank worktree metadata.
        let worktree_slot = match self.operation_state {
            None => SlotState::Loading,
            Some(OperationState::None) => match self.worktree_state {
                None | Some(WorktreeState::None) => SlotState::Empty,
                Some(state) => SlotState::Visible(Worktree(state)),
            },
            Some(state) => SlotState::Visible(Operation(state)),
        };
        let main_state_slot = match self.main_state {
            None => SlotState::Loading,
            Some(MainState::None) => SlotState::Empty,
            Some(state) => SlotState::Visible(Main(state)),
        };
        let upstream_slot = match self.upstream_divergence {
            None => SlotState::Loading,
            Some(Divergence::None) => SlotState::Empty,
            Some(state) => SlotState::Visible(Upstream(state)),
        };
        let user_marker_slot = match &self.user_marker {
            None => SlotState::Loading,
            Some(None) => SlotState::Empty,
            Some(Some(marker)) => SlotState::Visible(Marker(marker)),
        };

        // CRITICAL: Display order must match position indices for correct rendering.
        // Order: Working tree (0-2) → Worktree (3) → Main (4) → Remote (5) → User (6)
        [
            (PositionMask::STAGED, staged),
            (PositionMask::MODIFIED, modified),
            (PositionMask::UNTRACKED, untracked),
            (PositionMask::WORKTREE_STATE, worktree_slot),
            (PositionMask::MAIN_STATE, main_state_slot),
            (PositionMask::UPSTREAM_DIVERGENCE, upstream_slot),
            (PositionMask::USER_MARKER, user_marker_slot),
        ]
    }
}

enum SlotState<'a> {
    Loading,
    Empty,
    Visible(StatusSymbol<'a>),
}

#[derive(Clone, Copy)]
enum StatusSymbol<'a> {
    Staged,
    Modified,
    Untracked,
    Worktree(WorktreeState),
    Operation(OperationState),
    Main(MainState),
    Upstream(Divergence),
    Marker(&'a str),
}

impl StatusSymbol<'_> {
    fn label(self) -> Option<&'static str> {
        match self {
            Self::Staged => Some("staged files"),
            Self::Modified => Some("unstaged changes"),
            Self::Untracked => Some("untracked files"),
            Self::Worktree(state) => state.label(),
            Self::Operation(state) => state.label(),
            Self::Main(state) => state.label(),
            Self::Upstream(state) => state.label(),
            Self::Marker(_) => None,
        }
    }

    /// Put related states that are easy to confuse ahead of routine explanations.
    fn is_attention(self) -> bool {
        match self {
            Self::Operation(OperationState::Conflicts)
            | Self::Main(
                MainState::WouldConflict | MainState::Integrated(_) | MainState::Diverged,
            ) => true,
            Self::Staged
            | Self::Modified
            | Self::Untracked
            | Self::Worktree(
                WorktreeState::None
                | WorktreeState::BranchWorktreeMismatch
                | WorktreeState::DuplicateBranch
                | WorktreeState::Detached
                | WorktreeState::Prunable
                | WorktreeState::Locked
                | WorktreeState::Branch,
            )
            | Self::Operation(OperationState::None | OperationState::InProgress(_))
            | Self::Main(
                MainState::None
                | MainState::IsMain
                | MainState::Empty
                | MainState::SameCommit
                | MainState::Orphan
                | MainState::Ahead
                | MainState::Behind,
            )
            | Self::Upstream(
                Divergence::None
                | Divergence::InSync
                | Divergence::Ahead
                | Divergence::Behind
                | Divergence::Diverged,
            )
            | Self::Marker(_) => false,
        }
    }

    fn raw(self) -> String {
        match self {
            Self::Staged => "+".into(),
            Self::Modified => "!".into(),
            Self::Untracked => "?".into(),
            Self::Worktree(state) => state.to_string(),
            Self::Operation(state) => state.to_string(),
            Self::Main(state) => state.to_string(),
            Self::Upstream(state) => state.symbol().into(),
            Self::Marker(marker) => marker.into(),
        }
    }

    fn styled(self) -> String {
        use color_print::cformat;
        match self {
            Self::Staged | Self::Modified | Self::Untracked => cformat!("<cyan>{}</>", self.raw()),
            Self::Worktree(state) => match state {
                WorktreeState::Branch
                | WorktreeState::BranchWorktreeMismatch
                | WorktreeState::DuplicateBranch => cformat!("<dim>{state}</>"),
                _ => cformat!("<yellow>{state}</>"),
            },
            Self::Operation(state) => state.styled().unwrap_or_default(),
            Self::Main(state) => state.styled().unwrap_or_default(),
            Self::Upstream(state) => state.styled().unwrap_or_default(),
            Self::Marker(marker) => marker.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;
    use worktrunk::git::InProgressOperation;

    use super::*;

    // ============================================================================
    // format_raw_symbols Tests
    // ============================================================================

    #[test]
    fn explanations_follow_visible_terminal_slots() {
        let symbols = StatusSymbols {
            working_tree: Some(WorkingTreeStatus::new(false, true, false, true, true)),
            operation_state: Some(OperationState::Conflicts),
            worktree_state: Some(WorktreeState::Locked),
            main_state: Some(MainState::WouldConflict),
            upstream_divergence: Some(Divergence::Diverged),
            user_marker: Some(Some("⇡".into())),
        };
        assert_eq!(
            symbols.explanations().collect::<Vec<_>>(),
            [
                (false, "! unstaged changes".into()),
                (true, "✘ merge conflicts".into()),
                (true, "✗ would conflict".into()),
                (false, "⇅ diverged from remote".into()),
            ]
        );
    }

    #[test]
    fn test_format_raw_symbols_empty() {
        let symbols = StatusSymbols::default();
        assert!(symbols.format_raw().is_empty());
    }

    #[test]
    fn test_format_raw_symbols_each_category() {
        let working_tree = (StatusSymbols {
            working_tree: Some(WorkingTreeStatus::new(true, true, true, false, false)),
            ..Default::default()
        })
        .format_raw();
        assert_snapshot!(working_tree, @"+!?");

        let main_state = (StatusSymbols {
            main_state: Some(MainState::Ahead),
            ..Default::default()
        })
        .format_raw();
        assert_snapshot!(main_state, @"↑");

        let upstream = (StatusSymbols {
            upstream_divergence: Some(Divergence::Behind),
            ..Default::default()
        })
        .format_raw();
        assert_snapshot!(upstream, @"⇣");

        // Operation state takes priority over worktree state
        let operation = (StatusSymbols {
            operation_state: Some(OperationState::InProgress(InProgressOperation::Rebase)),
            ..Default::default()
        })
        .format_raw();
        assert_snapshot!(operation, @"↻");

        // Worktree metadata renders only once the operation-family gate
        // has resolved to "no operation" — otherwise we can't rule out
        // ✘↻ taking priority. Callers that want just the metadata
        // symbol must set both `operation_state` and `worktree_state`.
        let worktree = (StatusSymbols {
            operation_state: Some(OperationState::None),
            worktree_state: Some(WorktreeState::Locked),
            ..Default::default()
        })
        .format_raw();
        assert_snapshot!(worktree, @"⊞");

        let marker = (StatusSymbols {
            user_marker: Some(Some("\u{1f525}".to_string())),
            ..Default::default()
        })
        .format_raw();
        assert_snapshot!(marker, @"🔥");
    }

    #[test]
    fn test_format_raw_symbols_combined() {
        let result = (StatusSymbols {
            working_tree: Some(WorkingTreeStatus::new(true, false, false, false, false)),
            main_state: Some(MainState::Behind),
            upstream_divergence: Some(Divergence::Ahead),
            ..Default::default()
        })
        .format_raw();
        assert_snapshot!(result, @"+↓⇡");
    }

    /// Pin all gates together against the rendered cell's order.
    #[test]
    fn test_format_raw_symbols_follow_rendered_order() {
        let symbols = StatusSymbols {
            working_tree: Some(WorkingTreeStatus::new(false, true, false, false, false)),
            operation_state: Some(OperationState::None),
            worktree_state: Some(WorktreeState::BranchWorktreeMismatch),
            main_state: Some(MainState::Ahead),
            upstream_divergence: Some(Divergence::Diverged),
            user_marker: Some(Some("\u{1f525}".to_string())),
        };
        let raw = symbols.format_raw();
        assert_snapshot!(raw, @"!⚐↑⇅🔥");
        assert_eq!(
            raw,
            anstream::adapter::strip_str(&symbols.format_compact()).to_string(),
            "raw symbols must match the rendered cell with its ANSI stripped"
        );
    }

    #[test]
    fn test_format_raw_preserves_working_tree_glyphs() {
        let symbols = StatusSymbols {
            working_tree: Some(WorkingTreeStatus::new(true, true, true, true, true)),
            main_state: Some(MainState::Ahead),
            ..Default::default()
        };
        assert_eq!(symbols.format_raw(), "+!?»✘↑");
        assert_eq!(
            anstream::adapter::strip_str(&symbols.format_compact()).to_string(),
            "+!?↑"
        );
    }

    #[test]
    fn test_format_raw_worktree_gate_priority() {
        let mut symbols = StatusSymbols {
            worktree_state: Some(WorktreeState::Locked),
            main_state: Some(MainState::Ahead),
            ..Default::default()
        };
        // Metadata stays hidden until the operation gate resolves.
        assert_eq!(symbols.format_raw(), "↑");
        symbols.operation_state = Some(OperationState::InProgress(InProgressOperation::Rebase));
        assert_eq!(symbols.format_raw(), "↻↑");
        symbols.operation_state = Some(OperationState::None);
        assert_eq!(symbols.format_raw(), "⊞↑");
    }

    /// True iff every gate is either unresolved (`None`) or resolved to a
    /// "nothing to display" variant. Sanity check for `Default` /
    /// `None`-variant semantics of gate outputs.
    fn is_empty(s: &StatusSymbols) -> bool {
        let main_empty = s.main_state.is_none_or(|s| s == MainState::None);
        let op_empty = s.operation_state.is_none_or(|s| s == OperationState::None);
        let wt_state_empty = s.worktree_state.is_none_or(|s| s == WorktreeState::None);
        let upstream_empty = s.upstream_divergence.is_none_or(|s| s == Divergence::None);
        let working_tree_empty = s.working_tree.is_none_or(|wt| !wt.is_dirty());
        let user_marker_empty = s.user_marker.as_ref().is_none_or(|m| m.is_none());
        main_empty
            && op_empty
            && wt_state_empty
            && upstream_empty
            && working_tree_empty
            && user_marker_empty
    }

    #[test]
    fn test_working_tree_status_is_dirty() {
        // Empty status is not dirty
        assert!(!WorkingTreeStatus::default().is_dirty());

        // Each flag individually makes it dirty
        assert!(WorkingTreeStatus::new(true, false, false, false, false).is_dirty());
        assert!(WorkingTreeStatus::new(false, true, false, false, false).is_dirty());
        assert!(WorkingTreeStatus::new(false, false, true, false, false).is_dirty());
        assert!(WorkingTreeStatus::new(false, false, false, true, false).is_dirty());
        assert!(WorkingTreeStatus::new(false, false, false, false, true).is_dirty());

        // Multiple flags
        assert!(WorkingTreeStatus::new(true, true, true, true, true).is_dirty());
    }

    #[test]
    fn test_working_tree_status_to_symbols() {
        // Empty
        assert_eq!(WorkingTreeStatus::default().to_symbols(), "");

        // Individual symbols
        assert_eq!(
            WorkingTreeStatus::new(true, false, false, false, false).to_symbols(),
            "+"
        );
        assert_eq!(
            WorkingTreeStatus::new(false, true, false, false, false).to_symbols(),
            "!"
        );
        assert_eq!(
            WorkingTreeStatus::new(false, false, true, false, false).to_symbols(),
            "?"
        );
        assert_eq!(
            WorkingTreeStatus::new(false, false, false, true, false).to_symbols(),
            "»"
        );
        assert_eq!(
            WorkingTreeStatus::new(false, false, false, false, true).to_symbols(),
            "✘"
        );

        // Combined symbols (order: staged, modified, untracked, renamed, deleted)
        assert_eq!(
            WorkingTreeStatus::new(true, true, false, false, false).to_symbols(),
            "+!"
        );
        assert_eq!(
            WorkingTreeStatus::new(true, true, true, false, false).to_symbols(),
            "+!?"
        );
        assert_eq!(
            WorkingTreeStatus::new(true, true, true, true, true).to_symbols(),
            "+!?»✘"
        );
    }

    #[test]
    fn test_status_symbols_is_empty() {
        let symbols = StatusSymbols::default();
        assert!(is_empty(&symbols));

        let symbols = StatusSymbols {
            main_state: Some(MainState::Ahead),
            ..Default::default()
        };
        assert!(!is_empty(&symbols));

        let symbols = StatusSymbols {
            operation_state: Some(OperationState::InProgress(InProgressOperation::Rebase)),
            ..Default::default()
        };
        assert!(!is_empty(&symbols));

        let symbols = StatusSymbols {
            worktree_state: Some(WorktreeState::Locked),
            ..Default::default()
        };
        assert!(!is_empty(&symbols));

        let symbols = StatusSymbols {
            upstream_divergence: Some(Divergence::Ahead),
            ..Default::default()
        };
        assert!(!is_empty(&symbols));

        let symbols = StatusSymbols {
            working_tree: Some(WorkingTreeStatus::new(true, false, false, false, false)),
            ..Default::default()
        };
        assert!(!is_empty(&symbols));

        let symbols = StatusSymbols {
            user_marker: Some(Some("🔥".to_string())),
            ..Default::default()
        };
        assert!(!is_empty(&symbols));

        // Gates resolved to the "None" variant are still is_empty == true
        // (resolved, but nothing to show). This matches the pre-step-2
        // behavior for a cleanly-computed row that has no visible symbols.
        let symbols = StatusSymbols {
            main_state: Some(MainState::None),
            operation_state: Some(OperationState::None),
            worktree_state: Some(WorktreeState::None),
            upstream_divergence: Some(Divergence::None),
            working_tree: Some(WorkingTreeStatus::default()),
            user_marker: Some(None),
        };
        assert!(is_empty(&symbols));
    }

    #[test]
    fn test_status_symbols_format_compact() {
        // Empty symbols
        let symbols = StatusSymbols::default();
        assert_eq!(symbols.format_compact(), "");

        // Single symbol
        let symbols = StatusSymbols {
            main_state: Some(MainState::Ahead),
            ..Default::default()
        };
        assert_snapshot!(symbols.format_compact(), @"[2m↑[22m");

        // Multiple symbols
        let symbols = StatusSymbols {
            working_tree: Some(WorkingTreeStatus::new(true, true, false, false, false)),
            main_state: Some(MainState::Ahead),
            ..Default::default()
        };
        assert_snapshot!(symbols.format_compact(), @"[36m+[39m[36m![39m[2m↑[22m");
    }

    #[test]
    fn test_status_symbols_render_with_mask() {
        let symbols = StatusSymbols {
            main_state: Some(MainState::Ahead),
            ..Default::default()
        };
        let rendered = symbols.render_with_mask(&PositionMask::FULL, "·");
        assert_snapshot!(rendered, @"[2m·[0m  [2m·[0m[2m↑[22m[2m·[0m[2m·[0m");
    }

    /// The layout budgets the Status column from `FULL.total_width()`, so that
    /// number has to be what a rendered cell actually draws — otherwise a
    /// widened position overflows the column it was allocated. Both the
    /// all-loading cell and a fully-populated one are pinned, since every
    /// position pads to its allocated width in either state.
    #[test]
    fn test_full_mask_total_width_matches_rendered_cell() {
        use ansi_str::AnsiStr;
        use unicode_width::UnicodeWidthStr;

        let visible_width = |rendered: &str| UnicodeWidthStr::width(rendered.ansi_strip().as_ref());

        let loading = StatusSymbols::default().render_with_mask(&PositionMask::FULL, "·");
        assert_eq!(visible_width(&loading), PositionMask::FULL.total_width());

        let populated = StatusSymbols {
            working_tree: Some(WorkingTreeStatus::new(true, true, true, false, false)),
            operation_state: Some(OperationState::InProgress(InProgressOperation::Rebase)),
            worktree_state: Some(WorktreeState::None),
            main_state: Some(MainState::Ahead),
            upstream_divergence: Some(Divergence::Ahead),
            // Two columns wide, matching the USER_MARKER allocation.
            user_marker: Some(Some("🔥".to_string())),
        }
        .render_with_mask(&PositionMask::FULL, "·");
        assert_eq!(visible_width(&populated), PositionMask::FULL.total_width());
    }

    #[test]
    fn test_position_mask_width() {
        let mask = PositionMask::FULL;
        assert_eq!(mask.total_width(), 8);
        // Check expected widths for each position
        assert_eq!(mask.width(PositionMask::STAGED), 1);
        assert_eq!(mask.width(PositionMask::MODIFIED), 1);
        assert_eq!(mask.width(PositionMask::UNTRACKED), 1);
        assert_eq!(mask.width(PositionMask::WORKTREE_STATE), 1);
        assert_eq!(mask.width(PositionMask::MAIN_STATE), 1);
        assert_eq!(mask.width(PositionMask::UPSTREAM_DIVERGENCE), 1);
        assert_eq!(mask.width(PositionMask::USER_MARKER), 2);
    }
}
