//! Deprecation detection and migration.
//!
//! Scans config files for deprecated patterns and surfaces them to the user:
//! - Removed `list.task-timeout-ms` (`list.timeout-ms` bounds the collect phase)
//! - Removed `forge.hostname` (the forge CLI finds the host from the remote)
//! - Silently canonicalized `pre-create`/`post-create` hook aliases
//!
//! Each deprecated pattern is applied once in [`migrate`], which rewrites the
//! pattern into canonical form and reports what it changed. Detection and
//! migration run that exact same function, so a warning fires exactly when
//! `wt config update` would change the file — the two share one predicate and
//! cannot drift. The order in [`migrate`] is both the warning-emission order
//! and the migration order.
//!
//! Detection is purely in-memory — nothing writes to the filesystem from a
//! config load path. `check_and_migrate` returns the structurally migrated
//! content (for serde) and a `DeprecationInfo` describing what needs fixing.
//! Users materialize migrations explicitly via `wt config update` (which
//! overwrites the config file) or export them via
//! `wt config update --output <path>` (`-` for stdout).
//!
//! Per-path warning dedup still applies within a process so `wt list` doesn't
//! spam the same deprecation message from multiple config layers.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};

use anyhow::Context;
use color_print::cformat;

use crate::config::WorktrunkConfig;
use crate::shell_exec::Cmd;
use crate::styling::{
    eprint, eprintln, format_with_gutter, hint_message, info_message, suggest_command_in_dir,
    warning_message,
};

/// Which config file a deprecation pass is examining.
///
/// Replaces the string labels that used to travel with each check: the kind
/// derives the display label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFileKind {
    /// `~/.config/worktrunk/config.toml` — the file `wt config update` rewrites.
    User,
    /// The system-wide config layer (same schema as user config; never
    /// rewritten by `wt config update`).
    System,
    /// The repo's `.config/wt.toml`.
    Project,
}

impl ConfigFileKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "User config",
            Self::System => "System config",
            Self::Project => "Project config",
        }
    }
}

/// Tracks which config paths have already shown deprecation warnings this process.
/// Prevents repeated warnings when config is loaded multiple times.
static WARNED_DEPRECATED_PATHS: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Set once the "Run wt config show..." hint has been emitted this process,
/// so multiple deprecated configs (user + project) share a single hint line.
static DEPRECATION_HINT_EMITTED: OnceLock<()> = OnceLock::new();

/// Latch that silences config deprecation/unknown-field warnings for the rest
/// of the process. Set by shell completion, picker, statusline, and help paths
/// — surfaces where stderr output would appear above the user's prompt or TUI.
static SUPPRESS_WARNINGS: OnceLock<()> = OnceLock::new();

pub fn suppress_warnings() {
    let _ = SUPPRESS_WARNINGS.set(());
}

/// Whether [`suppress_warnings`] latched this process. Consulted by warning
/// emitters outside this module (e.g. the `wt list` invalid-schema warning) so
/// suppressed surfaces like the statusline stay clean.
pub fn warnings_suppressed() -> bool {
    SUPPRESS_WARNINGS.get().is_some()
}

/// Tracks which config paths have already shown unknown field warnings this process.
/// Prevents repeated warnings when config is loaded multiple times.
static WARNED_UNKNOWN_PATHS: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// One deprecated config pattern, carrying the payload its warning needs.
///
/// Each variant maps to a single `format_deprecation_warnings` arm. Silently
/// migrated patterns (the `-create` → `-start` hook rename) have NO variant —
/// they produce no warning by construction.
#[derive(Debug, Clone)]
pub enum DeprecationKind {
    /// `task-timeout-ms` under `[list]` (removed — `[list] timeout-ms` bounds
    /// the collect phase).
    ListTaskTimeout,
    /// `hostname` under `[forge]` (removed — the forge CLI finds the host from
    /// the remote).
    ForgeHostname,
}

/// All deprecation patterns detected in a config file, in the order their
/// warnings are emitted.
///
/// Pure data with no path/label context. Used by both config loading (brief
/// warnings) and `wt config show` (full details). Empty when nothing is
/// deprecated.
pub type Deprecations = Vec<DeprecationKind>;

/// Rewrite every deprecated pattern in `doc`, returning whether it changed and
/// one [`DeprecationKind`] per warning, in emission order.
///
/// `test_warning_fires_iff_update_changes` pins the invariant that warnings
/// fire exactly when `wt config update` changes the file, and what an update
/// writes raises neither deprecation nor unknown-field warnings.
fn migrate(doc: &mut toml_edit::DocumentMut, file: ConfigFileKind) -> (bool, Deprecations) {
    let mut kinds = Vec::new();
    // pre-create/post-create → pre-start/post-start. Silent: the creation
    // hook rename is paused (see #2838) — both names load via serde aliases,
    // but in-memory migration to canonical keeps unknown-key analysis
    // (`unknown_tree`) coherent for the table and array-of-tables forms,
    // where serde aliases on the field don't cover every shape.
    let renamed = canonicalize_hook_keys(doc);
    // list.task-timeout-ms — removed; `[list] timeout-ms` bounds the collect
    // phase, and the drain has its own fallback bound.
    if for_each_config_table_mut(doc, |scope, table| {
        remove_section_key_in(table, scope, "list", "task-timeout-ms")
    }) {
        kinds.push(DeprecationKind::ListTaskTimeout);
    }
    // forge.hostname — removed; the forge CLI finds the host from the remote
    // (see `git::repository::remotes`). `[forge]` is valid at the top level
    // only in project config and under `[projects."<id>"]` only in user and
    // system config, so each kind rewrites only its own scope and leaves a
    // misplaced section to the wrong-config warning.
    if for_each_config_table_mut(doc, |scope, table| {
        scope.is_none() == (file == ConfigFileKind::Project)
            && remove_section_key_in(table, scope, "forge", "hostname")
    }) {
        kinds.push(DeprecationKind::ForgeHostname);
    }
    (renamed || !kinds.is_empty(), kinds)
}

/// Scope walk: apply `f` mutably to the top-level table (scope
/// `None`) and to each `[projects."key"]` table (scope `Some(key)`), returning
/// whether any scope reported a change.
///
/// Both the `projects` container and each entry inside it can be written as a
/// standard table or inline (`"host/org/repo" = { list = { task-timeout-ms = 500 } }`),
/// and `toml_edit` surfaces those as different node types. Every rule routed
/// through this walk sees the same scopes either way: an inline entry is
/// migrated through a table view and written back inline, so a shape the user
/// chose can't decide whether their config gets migrated.
fn for_each_config_table_mut(
    doc: &mut toml_edit::DocumentMut,
    mut f: impl FnMut(Option<&str>, &mut toml_edit::Table) -> bool,
) -> bool {
    let mut modified = f(None, doc.as_table_mut());
    match doc.get_mut("projects") {
        Some(toml_edit::Item::Table(projects)) => {
            for (key, entry) in projects.iter_mut() {
                let scope = key.get();
                modified |= match entry {
                    toml_edit::Item::Table(table) => f(Some(scope), table),
                    toml_edit::Item::Value(value) => migrate_inline_scope(scope, value, &mut f),
                    _ => false,
                };
            }
        }
        Some(toml_edit::Item::Value(toml_edit::Value::InlineTable(projects))) => {
            for (key, entry) in projects.iter_mut() {
                modified |= migrate_inline_scope(key.get(), entry, &mut f);
            }
        }
        _ => {}
    }
    modified
}

/// Apply `f` to an inline `[projects."key"]` entry through a table view,
/// writing the result back inline only when `f` reported a change so an
/// untouched entry keeps its original formatting.
///
/// That write-back is what `f` owes in return: a rule that mutates the scope
/// table while reporting no change keeps its edit on the standard-table path
/// and loses it here, so the shape would decide the outcome again — the bug
/// this walk exists to close.
fn migrate_inline_scope<F>(scope: &str, entry: &mut toml_edit::Value, f: &mut F) -> bool
where
    F: FnMut(Option<&str>, &mut toml_edit::Table) -> bool,
{
    let toml_edit::Value::InlineTable(inline) = entry else {
        return false;
    };
    let mut as_table = inline.clone().into_table();
    if !f(Some(scope), &mut as_table) {
        return false;
    }
    *inline = as_table.into_inline_table();
    true
}

/// Rename the `pre-create`/`post-create` hook aliases to `pre-start`/`post-start`,
/// in every config scope (see [`for_each_config_table_mut`]).
fn canonicalize_hook_keys(doc: &mut toml_edit::DocumentMut) -> bool {
    for_each_config_table_mut(doc, |_, table| {
        let pre = rename_hook_key(table, "pre-create", "pre-start");
        let post = rename_hook_key(table, "post-create", "post-start");
        pre || post
    })
}

/// Rename `old_key` to `new_key` in `table`, keeping the comment lines above it.
///
/// Skips a table where `new_key` already exists — the user has already
/// consolidated there, and clobbering their canonical value would lose config.
/// The rewrite preserves the value shape (string, `[table]`, or
/// `[[array-of-tables]]`) since it moves the `Item` unchanged.
fn rename_hook_key(table: &mut toml_edit::Table, old_key: &str, new_key: &str) -> bool {
    if table.contains_key(new_key) {
        return false;
    }
    let Some((key, item)) = table.remove_entry(old_key) else {
        return false;
    };
    let renamed = toml_edit::Key::new(new_key).with_leaf_decor(key.leaf_decor().clone());
    table.insert_formatted(&renamed, item);
    true
}

/// Remove `key` from a top-level `section` in a table, dropping a
/// `[projects."<id>"]`-scoped section that the removal empties.
///
/// The project scope drops the section it empties, leaving nothing behind at a
/// path the user's remaining config never mentions, while a top-level one keeps
/// its position and the comments above its header.
///
/// A section can be written as a section table (`[list]`) or inline
/// (`list = { … }`); `toml_edit` surfaces these as different node types, so
/// each shape gets its own branch.
fn remove_section_key_in(
    table: &mut toml_edit::Table,
    scope: Option<&str>,
    section: &str,
    key: &str,
) -> bool {
    let (removed, now_empty) = match table.get_mut(section) {
        Some(toml_edit::Item::Table(t)) => (t.remove(key).is_some(), t.is_empty()),
        Some(toml_edit::Item::Value(toml_edit::Value::InlineTable(it))) => {
            (it.remove(key).is_some(), it.is_empty())
        }
        _ => return false,
    };
    if removed && now_empty && scope.is_some() {
        table.remove(section);
    }
    removed
}

/// Apply all TOML-level migrations to config content.
///
/// Parses the TOML, applies all structural migrations, and returns the result.
/// Called by load paths that only need structural migration. `check_and_migrate()`
/// reuses the same migration path when it also needs to emit warnings.
pub fn migrate_content(content: &str, file: ConfigFileKind) -> String {
    let Ok(mut doc) = content.parse::<toml_edit::DocumentMut>() else {
        return content.to_string();
    };
    if migrate(&mut doc, file).0 {
        doc.to_string()
    } else {
        content.to_string()
    }
}

/// Information about deprecated config patterns that were found.
///
/// Detection result plus display context (paths, labels). No filesystem side
/// effects — `check_and_migrate` never touches the filesystem; `wt config
/// update` rewrites the config under an explicit user action.
#[derive(Debug)]
pub struct DeprecationInfo {
    /// Path to the config file with deprecations
    pub config_path: PathBuf,
    /// All detected deprecations
    pub deprecations: Deprecations,
    /// Which config file this is; derives the display label.
    pub kind: ConfigFileKind,
    /// Main worktree path when viewing from a linked worktree (for `-C` in hints)
    pub main_worktree_path: Option<PathBuf>,
}

impl DeprecationInfo {
    /// Display label for this config file (e.g., "User config").
    pub fn label(&self) -> &'static str {
        self.kind.label()
    }
}

/// Result of checking config content for deprecations.
///
/// `migrated_content` is the structurally migrated TOML used for serde loading.
/// `info` is present only when user-visible deprecations were detected.
#[derive(Debug)]
pub struct CheckAndMigrateResult {
    pub info: Option<DeprecationInfo>,
    pub migrated_content: String,
}

/// Check config content for deprecated patterns.
///
/// Pure with respect to the filesystem — never rewrites config. The user
/// materializes migrations by running `wt config update` or exports the result
/// instead of applying it in place via `wt config update --output <path>`.
/// Deprecation warnings still go to stderr when `emit_inline_warnings` is set.
///
/// Set `warn_and_migrate` to false when project config is not actionable. A
/// linked worktree cannot update the file, but read-only output remains
/// actionable and passes true.
///
/// `kind` names the config file being checked and derives the warning label.
///
/// `repo` is used to resolve the primary worktree path for the "run this from
/// the main worktree" hint when viewing project config from a linked worktree.
///
/// When `emit_inline_warnings` is true, per-kind deprecation warnings are printed to stderr
/// with a hint pointing at `wt config show`/`wt config update`, or at editing the file for
/// the system config, which `wt config update` never rewrites. When false, nothing is
/// printed and the caller is expected to render via `format_deprecation_details`;
/// `wt config show` and `wt config update` pass false.
///
/// Warnings are deduplicated per path per process.
///
/// Returns the structurally migrated content for serde loading, plus optional
/// deprecation info when user-visible deprecations were found.
pub fn check_and_migrate(
    path: &Path,
    content: &str,
    warn_and_migrate: bool,
    kind: ConfigFileKind,
    repo: Option<&crate::git::Repository>,
    emit_inline_warnings: bool,
) -> anyhow::Result<CheckAndMigrateResult> {
    // Parse once — shared by detection and migration. Invalid TOML returns
    // empty deprecations and the original content so serde surfaces the syntax
    // error.
    let (deprecations, migrated_content) = match content.parse::<toml_edit::DocumentMut>() {
        Ok(mut doc) => {
            let (modified, deprecations) = migrate(&mut doc, kind);
            let migrated_content = if modified {
                doc.to_string()
            } else {
                content.to_string()
            };
            (deprecations, migrated_content)
        }
        Err(_) => (Vec::new(), content.to_string()),
    };

    if deprecations.is_empty() {
        return Ok(CheckAndMigrateResult {
            info: None,
            migrated_content,
        });
    }

    let info = DeprecationInfo {
        config_path: path.to_path_buf(),
        deprecations,
        kind,
        main_worktree_path: if !warn_and_migrate {
            repo.and_then(|r| r.repo_path().ok())
                .map(|p| p.to_path_buf())
        } else {
            None
        },
    };

    // Skip warning entirely if not in main worktree (for project config)
    if !warn_and_migrate {
        return Ok(CheckAndMigrateResult {
            info: Some(info),
            migrated_content,
        });
    }

    // Deduplicate warnings per path per process
    let canonical_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    {
        let mut guard = WARNED_DEPRECATED_PATHS
            .lock()
            .map_err(|e| anyhow::anyhow!("failed to lock deprecation warning tracker: {e}"))?;
        if guard.contains(&canonical_path) {
            return Ok(CheckAndMigrateResult {
                info: Some(info),
                migrated_content,
            });
        }
        guard.insert(canonical_path);
    }

    // For non-config-show commands, emit per-kind warnings but skip the diff.
    // The diff is reserved for `wt config show`, where the user has opted into
    // details.
    if emit_inline_warnings && !warnings_suppressed() {
        let warnings = format_warning_lines(info.deprecations.iter(), info.label());
        eprint!("{warnings}");
        if kind == ConfigFileKind::System {
            // `wt config update` never rewrites the system config, and the
            // per-path dedup above already limits this to once per process.
            eprintln!(
                "{}",
                hint_message(cformat!(
                    "<underline>wt config update</> leaves the system config unchanged; to apply updates, edit <underline>{}</>",
                    crate::path::format_path_for_display(path)
                ))
            );
        } else if DEPRECATION_HINT_EMITTED.set(()).is_ok() {
            eprintln!(
                "{}",
                hint_message(cformat!(
                    "To see details, run <underline>wt config show</>; to apply updates, run <underline>wt config update</>"
                ))
            );
        }
        std::io::stderr().flush().ok();
    }

    Ok(CheckAndMigrateResult {
        info: Some(info),
        migrated_content,
    })
}

/// Render the `Proposed diff:` block for a migration, or a warning line when
/// git cannot produce the patch.
///
/// The three outcomes of `format_migration_diff` stay distinct here: an
/// identical pair renders nothing, a differing pair renders the patch, and a
/// git failure renders a warning rather than disappearing. Both consumers
/// (`wt config show` and `wt config update`) go through this so neither can
/// present a failed diff as "no changes"; the migration itself is computed in
/// memory and is unaffected, so a broken renderer degrades the preview rather
/// than failing the command.
///
/// Returns a string ending in a newline, or empty when there is nothing to show.
pub fn format_migration_diff_block(original: &str, migrated: &str, label: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    match format_migration_diff(original, migrated, label) {
        Ok(Some(diff)) => {
            let _ = writeln!(out, "{}", info_message("Proposed diff:"));
            let _ = writeln!(out, "{diff}");
        }
        Ok(None) => {}
        Err(e) => {
            let _ = writeln!(
                out,
                "{}",
                warning_message("Could not render the proposed diff")
            );
            // `{e:#}` rather than `to_string()`: the git-failure arm bails with
            // the whole payload, but a spawn or tempfile failure carries its
            // cause one `.context` layer down, and plain Display drops it.
            let _ = writeln!(out, "{}", format_with_gutter(&format!("{e:#}"), None));
        }
    }
    out
}

/// Render a colored unified diff between `original` and `migrated`, with
/// `label` shown as the file name in the diff header (e.g. `config.toml`).
///
/// Uses a private tempdir containing two files named `<label>/current` and
/// `<label>/migrated`; `git diff --no-index` is invoked from inside that
/// tempdir so the diff header shows clean relative paths. The tempdir is
/// dropped on return. Returns `Ok(None)` when the contents match.
///
/// `--no-ext-diff` keeps the patch worktrunk's own: a user's `diff.external`
/// program would otherwise be handed these two temp files and could emit
/// something that isn't a patch, block on a GUI, or die and take the preview
/// with it.
///
/// `git diff --no-index` exits 0 when the files match and 1 when they differ,
/// so those two are the answer and anything else is a failure. Branching on
/// stdout alone conflated "no changes" with "git refused to run" — the shape
/// this guards against (#4118).
fn format_migration_diff(
    original: &str,
    migrated: &str,
    label: &str,
) -> anyhow::Result<Option<String>> {
    #[expect(
        clippy::disallowed_methods,
        reason = "production code; the disallowed-methods rule targets the test suite (#4692)"
    )]
    let dir = tempfile::tempdir().context("failed to create tempdir for migration diff")?;
    let subdir = dir.path().join(label);
    std::fs::create_dir(&subdir).context("failed to create subdir in fresh tempdir")?;
    std::fs::write(subdir.join("current"), original)
        .context("failed to write current config to tempfile")?;
    std::fs::write(subdir.join("migrated"), migrated)
        .context("failed to write migrated config to tempfile")?;

    let output = Cmd::new("git")
        .args([
            "diff",
            "--no-index",
            "--no-ext-diff",
            "--color=always",
            "-U3",
            "--",
        ])
        .arg(format!("{label}/current"))
        .arg(format!("{label}/migrated"))
        .current_dir(dir.path())
        .run()
        .context("failed to run git diff --no-index")?;

    match output.status.code() {
        Some(0) => Ok(None),
        Some(1) => Ok(Some(format_with_gutter(
            String::from_utf8_lossy(&output.stdout).trim_end(),
            None,
        ))),
        // `ExitStatus`'s own rendering covers a signal-killed child too, so
        // there is no separate arm for one.
        _ => anyhow::bail!(
            "git diff --no-index, {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim_end()
        ),
    }
}

/// Format deprecation warning lines (without apply hints or diff).
///
/// Used by both `format_deprecation_details` (which adds the `wt config update`
/// hint and diff) and `wt config update` (which applies directly).
pub fn format_deprecation_warnings(info: &DeprecationInfo) -> String {
    format_warning_lines(&info.deprecations, info.label())
}

/// Render one `warning_message` line per kind. The kinds arrive in emission
/// order, so a single pass reproduces the original output verbatim.
fn format_warning_lines<'a>(
    kinds: impl IntoIterator<Item = &'a DeprecationKind>,
    label: &str,
) -> String {
    use std::fmt::Write;
    let mut out = String::new();

    for kind in kinds {
        match kind {
            DeprecationKind::ListTaskTimeout => {
                let _ = writeln!(
                    out,
                    "{}",
                    warning_message(cformat!(
                        "{label}: <bold>list.task-timeout-ms</> is no longer used — <bold>list.timeout-ms</> bounds the collect phase"
                    ))
                );
            }
            DeprecationKind::ForgeHostname => {
                let _ = writeln!(
                    out,
                    "{}",
                    warning_message(cformat!(
                        "{label}: <bold>forge.hostname</> is no longer used — the forge CLI finds the host from the remote"
                    ))
                );
            }
        }
    }

    out
}

/// Format deprecation details for display (for use by `wt config show`).
///
/// Returns formatted output including:
/// - Warning message listing deprecated patterns
/// - Migration hint with apply command
/// - Inline diff showing the changes
///
/// `original_content` is the current on-disk config and `migrated` is the
/// migrated content already computed by [`check_and_migrate`], so this
/// function has no filesystem side effects other than the tempdir used briefly
/// for `git diff`.
pub fn format_deprecation_details(
    info: &DeprecationInfo,
    original_content: &str,
    migrated: &str,
) -> String {
    use std::fmt::Write;
    let mut out = format_deprecation_warnings(info);

    if let Some(main_path) = &info.main_worktree_path {
        // In a linked worktree — the user needs to run update from the primary.
        let cmd = suggest_command_in_dir(main_path, "config", &["update"], &[]);
        let _ = writeln!(
            out,
            "{}",
            hint_message(cformat!("To apply these updates, run <underline>{cmd}</>"))
        );
        return out;
    }

    let _ = writeln!(
        out,
        "{}",
        hint_message(cformat!(
            "To apply these updates, run <underline>wt config update</>"
        ))
    );

    let label = info
        .config_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    out.push_str(&format_migration_diff_block(
        original_content,
        migrated,
        &label,
    ));

    out
}

/// Returns the config location where this key belongs, if it's in the wrong config.
///
/// Generic over `C`, the config type where the key was found. If the key would
/// be valid in `C::Other`, returns that config's description.
///
/// For example, `key_belongs_in::<ProjectConfig>("skip-shell-integration-prompt")`
/// returns `Some("user config")`.
/// Returns `None` if the key is truly unknown (not valid in either config).
pub fn key_belongs_in<C: WorktrunkConfig>(key: &str) -> Option<&'static str> {
    C::Other::is_valid_key(key).then(C::Other::description)
}

/// `[commit.generation]` sub-keys that belong only in user config.
///
/// `[commit.generation]` is itself a valid *project* config section — but only
/// for `template-append`, the project-wide commit convention shared across the
/// team. The LLM `command` and the full prompt templates are resolved from
/// user/system config only. Putting them in a project `.config/wt.toml` is a
/// common, easily-missed mistake (see #2774).
///
/// `is_valid_key` only knows top-level keys, so misplaced *nested* keys can't
/// be classified by [`key_belongs_in`]. Since `commit` is now a legitimate
/// project section, `unknown_tree` flags just these offending leaves; without
/// this list they'd surface as a bare "unknown field" instead of a redirect.
///
/// These paths are schema-valid in user config, so they only ever surface as
/// unknown-nested under *project* config; [`nested_key_belongs_in`] therefore
/// needs no config-type gate. The list is kept in sync with
/// `CommitGenerationConfig` by `user_only_commit_generation_paths_track_schema`.
const USER_ONLY_COMMIT_GENERATION_PATHS: &[&str] = &[
    "commit.generation.command",
    "commit.generation.template",
    "commit.generation.squash-template",
];

/// Returns the config where a misplaced *nested* key belongs.
///
/// The nested analog of [`key_belongs_in`], for the one case that needs a
/// redirect: user-only `[commit.generation]` keys placed in project config
/// (see `USER_ONLY_COMMIT_GENERATION_PATHS`). Returns `None` for ordinary
/// unknown nested paths (typos), which stay "unknown field".
pub fn nested_key_belongs_in<C: WorktrunkConfig>(path: &str) -> Option<&'static str> {
    USER_ONLY_COMMIT_GENERATION_PATHS
        .contains(&path)
        .then(C::Other::description)
}

/// Note appended to a "belongs in the other config" warning when the
/// misplaced key also has a `[projects."<id>"]` form in user config, which is
/// usually what the user was reaching for. A user key in project config is an
/// attempt to scope a personal setting to one repo; a project key in user
/// config (`forge`) is an attempt to set it without touching the repo's
/// committed file. The `[projects."<id>"]` table does both directly.
///
/// `key` is the misplaced key (`worktree-path`, or a dotted path like
/// `list.columns`); the note only fires when its top-level segment is a field
/// of that table (see [`is_user_project_override_key`](crate::config::is_user_project_override_key)).
/// Root-only user settings — `skip-shell-integration-prompt`,
/// `skip-commit-generation-prompt` — have no `[projects."<id>"]` form and no
/// per-repo semantics, so following the note would just produce a fresh
/// "unknown field"; they get no note.
///
/// Keyed off the destination *description* rather than a config-type gate so
/// both warning formatters (load-time and `config show`) can share it — they
/// hold only the `other_description` string, not the config type.
pub fn scope_to_repo_note(other_description: &str, key: &str) -> Option<&'static str> {
    let top_level = key.split('.').next().unwrap_or(key);
    if !crate::config::is_user_project_override_key(top_level) {
        return None;
    }
    if other_description == crate::config::UserConfig::description() {
        return Some(r#"to scope it to this repo, add it under [projects."<id>"] in user config"#);
    }
    // The reverse redirect — a project-config key found in user config — earns
    // the note only for a whole top-level table (`forge`): its
    // `[projects."<id>"]` field has the same shape, so the move is valid as
    // written. A nested path (`list.url`) names a field the projects-entry
    // type doesn't have, and its correct home really is project config.
    (other_description == crate::config::ProjectConfig::description() && !key.contains('.'))
        .then_some(r#"to set it from user config, add it under [projects."<id>"]"#)
}

/// Warn about unknown fields in a config file.
///
/// Generic over `C`, the config type being loaded. Classification is shared
/// with `config show` via [`collect_unknown_warnings`](crate::config::collect_unknown_warnings);
/// this wrapper adds per-path deduplication and stderr emission.
///
/// `kind` derives the label shown in the warning message.
pub fn warn_unknown_fields<C: WorktrunkConfig>(
    raw_contents: &str,
    path: &Path,
    kind: ConfigFileKind,
) {
    let label = kind.label();
    if warnings_suppressed() {
        return;
    }

    let warnings = crate::config::collect_unknown_warnings::<C>(raw_contents);
    if warnings.is_empty() {
        return;
    }

    // Deduplicate warnings per path per process
    let canonical_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    {
        let mut guard = WARNED_UNKNOWN_PATHS.lock().unwrap();
        if guard.contains(&canonical_path) {
            return; // Already warned, skip
        }
        guard.insert(canonical_path);
    }

    for warning in warnings {
        eprintln!("{}", warning_message(format_load_warning(label, &warning)));
    }

    // Flush stderr to ensure output appears before any subsequent messages
    std::io::stderr().flush().ok();
}

fn format_load_warning(label: &str, warning: &crate::config::UnknownWarning) -> String {
    use crate::config::UnknownWarning;
    match warning {
        UnknownWarning::TopLevelUnknown { key } => {
            cformat!("{label} has unknown field <bold>{key}</> (will be ignored)")
        }
        UnknownWarning::TopLevelWrongConfig {
            key,
            other_description,
        } => with_scope_note(
            cformat!(
                "{label} has key <bold>{key}</> which belongs in {other_description} (will be ignored)"
            ),
            other_description,
            key,
        ),
        UnknownWarning::NestedWrongConfig {
            path,
            other_description,
        } => with_scope_note(
            cformat!(
                "{label} has key <bold>{path}</> which belongs in {other_description} (will be ignored)"
            ),
            other_description,
            path,
        ),
        UnknownWarning::NestedUnknown { path } => {
            cformat!("{label} has unknown field <bold>{path}</> (will be ignored)")
        }
    }
}

/// Append the project-scoped-user-config note to `message` when the misplaced
/// `key`'s destination is user config and it's a `[projects."<id>"]` field
/// (see [`scope_to_repo_note`]). Joined with a semicolon per the house style
/// for related clauses. The note is plain text so its `[projects."<id>"]`
/// placeholder isn't parsed as color-print markup. Shared with `config show`
/// via [`crate::config::with_scope_note`] so the caveat lives in one place.
pub fn with_scope_note(message: String, other_description: &str, key: &str) -> String {
    match scope_to_repo_note(other_description, key) {
        Some(note) => format!("{message}; {note}"),
        None => message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ansi_str::AnsiStr;
    use insta::assert_snapshot;

    fn detect_deprecations_from_doc(
        doc: &toml_edit::DocumentMut,
        file: ConfigFileKind,
    ) -> Deprecations {
        migrate(&mut doc.clone(), file).1
    }

    fn detect_deprecations(content: &str) -> Deprecations {
        let Ok(doc) = content.parse::<toml_edit::DocumentMut>() else {
            return Vec::new();
        };
        detect_deprecations_from_doc(&doc, ConfigFileKind::Project)
    }

    fn migrate_content(content: &str) -> String {
        super::migrate_content(content, ConfigFileKind::Project)
    }

    fn compute_migrated_content(content: &str) -> String {
        super::migrate_content(content, ConfigFileKind::Project)
    }

    /// Generate a unified diff between original and migrated content.
    fn migration_diff(original: &str, migrated: &str) -> String {
        use similar::{ChangeTag, TextDiff};
        let diff = TextDiff::from_lines(original, migrated);
        let mut output = String::new();
        for change in diff.iter_all_changes() {
            let sign = match change.tag() {
                ChangeTag::Delete => "-",
                ChangeTag::Insert => "+",
                ChangeTag::Equal => " ",
            };
            output.push_str(&format!("{}{}", sign, change));
        }
        output
    }

    /// `USER_ONLY_COMMIT_GENERATION_PATHS` must stay in sync with
    /// `CommitGenerationConfig`: every key except the project-valid
    /// `template-append`. If a field is added to that struct without updating
    /// the list, a misplaced key would silently degrade to "unknown field".
    #[test]
    fn user_only_commit_generation_paths_track_schema() {
        let mut expected =
            crate::config::schema_property_names::<crate::config::CommitGenerationConfig>();
        expected.retain(|k| k != "template-append");
        let mut expected: Vec<String> = expected
            .iter()
            .map(|k| format!("commit.generation.{k}"))
            .collect();
        expected.sort();

        let mut actual: Vec<String> = USER_ONLY_COMMIT_GENERATION_PATHS
            .iter()
            .map(|s| s.to_string())
            .collect();
        actual.sort();

        assert_eq!(actual, expected);
    }

    #[test]
    fn test_check_and_migrate_returns_migrated_content() {
        let content = "\n[list]\ntask-timeout-ms = 500\n";

        let result = check_and_migrate(
            std::path::Path::new("/tmp/config.toml"),
            content,
            true,
            ConfigFileKind::User,
            None,
            false,
        )
        .unwrap();

        assert_eq!(result.migrated_content, migrate_content(content));
        assert!(result.info.is_some());
    }

    #[test]
    fn test_warning_fires_iff_update_changes() {
        let untouched = [
            // retired deprecations are left for generic unknown-field / template-error handling
            "[ci]\nplatform = \"github\"\n",
            "[commit-generation]\ncommand = \"llm\"\n",
            "[select]\npager = \"delta\"\n",
            "[merge]\nno-ff = true\n",
            "[switch]\nno-cd = true\n",
            "[projects.\"github.com/u/r\"]\napproved-commands = [\"npm test\"]\n",
            "worktree-path = \"../{{ repo_root }}.{{ branch }}\"\n",
            "switch = { picker = { timeout-ms = 500 } }\n",
        ];
        // `forge` is valid at the top level only in project config and under
        // `[projects."<id>"]` only in user and system config; the misplaced
        // scope is left to the wrong-config warning.
        let untouched_by_kind = [
            (
                ConfigFileKind::Project,
                "[projects.\"github.com/u/r\".forge]\nhostname = \"ghe.example\"\n",
            ),
            (
                ConfigFileKind::User,
                "[forge]\nhostname = \"ghe.example\"\n",
            ),
            (
                ConfigFileKind::System,
                "[forge]\nhostname = \"ghe.example\"\n",
            ),
        ];
        let project = |content| (ConfigFileKind::Project, content);
        for (kind, content) in untouched.map(project).into_iter().chain(untouched_by_kind) {
            let doc: toml_edit::DocumentMut = content.parse().unwrap();
            assert!(
                detect_deprecations_from_doc(&doc, kind).is_empty(),
                "no warning expected for {kind:?}:\n{content}"
            );
            assert_eq!(
                super::migrate_content(content, kind),
                content,
                "no rewrite expected for {kind:?}:\n{content}"
            );
        }

        let rewritten = [
            "[forge]\nhostname = \"ghe.example\"\n",
            "[list]\ntask-timeout-ms = 500\n",
            "list = { task-timeout-ms = 500 }\n",
            "[projects.\"github.com/u/r\".list]\ntask-timeout-ms = 500\n",
            "[projects.\"github.com/u/r\"]\nlist = { task-timeout-ms = 500 }\n",
            // the project scope itself written inline, and the whole
            // `projects` container written inline: the scope walk reaches
            // both, so the shape doesn't decide whether a rule fires
            "[projects]\n\"github.com/u/r\" = { list = { task-timeout-ms = 500 } }\n",
            "projects = { \"github.com/u/r\" = { list = { task-timeout-ms = 500 } } }\n",
        ];
        let rewritten_by_kind = [
            (
                ConfigFileKind::User,
                "[projects.\"github.com/u/r\".forge]\nhostname = \"ghe.example\"\n",
            ),
            (
                ConfigFileKind::System,
                "[projects.\"github.com/u/r\"]\nforge = { hostname = \"ghe.example\" }\n",
            ),
        ];
        for (kind, content) in rewritten.map(project).into_iter().chain(rewritten_by_kind) {
            let detect =
                |content: &str| detect_deprecations_from_doc(&content.parse().unwrap(), kind);
            assert!(
                !detect(content).is_empty(),
                "warning expected for {kind:?}:\n{content}"
            );
            let migrated = super::migrate_content(content, kind);
            assert_ne!(
                &migrated, content,
                "rewrite expected for {kind:?}:\n{content}"
            );
            // The user-visible loop closes: applying the update silences the
            // warning.
            assert!(
                detect(&migrated).is_empty(),
                "no warning expected after update for {kind:?}:\n{migrated}"
            );
            // …and closes it for the *other* warning channel too: the update
            // must not write a key that the unknown-field check then flags
            // forever.
            let unknown: Vec<_> =
                crate::config::collect_unknown_warnings::<crate::config::UserConfig>(&migrated)
                    .into_iter()
                    .filter(|w| {
                        matches!(
                            w,
                            crate::config::UnknownWarning::TopLevelUnknown { .. }
                                | crate::config::UnknownWarning::NestedUnknown { .. }
                        )
                    })
                    .collect();
            assert!(
                unknown.is_empty(),
                "update must not write unknown fields, got {unknown:?} for:\n{migrated}"
            );
        }
    }

    /// `forge.hostname` migrates only in its valid scope: a top-level `[forge]`
    /// in user or system config is misplaced, so removing only `hostname` would
    /// leave a bare `[forge]` that warns on every load after `wt config update`.
    /// The rule leaves it to the unknown-field check there, while
    /// `[projects."<id>".forge]` in user config still migrates. Project config
    /// is the mirror image: its top-level `[forge]` migrates and a
    /// `[projects."<id>"]` scope is left to the wrong-config warning.
    #[test]
    fn test_forge_hostname_migrates_only_in_its_valid_scope() {
        let content = "[forge]\nhostname = \"ghe.example\"\n";
        for kind in [ConfigFileKind::User, ConfigFileKind::System] {
            let result = check_and_migrate(
                Path::new("/tmp/test-user-forge-hostname.toml"),
                content,
                true,
                kind,
                None,
                false,
            )
            .unwrap();
            assert!(
                result.info.is_none(),
                "no deprecation expected for {kind:?}"
            );
            assert_eq!(result.migrated_content, content);
            assert_eq!(super::migrate_content(content, kind), content);
        }

        let warnings =
            crate::config::collect_unknown_warnings::<crate::config::UserConfig>(content);
        assert!(
            matches!(
                warnings.as_slice(),
                [crate::config::UnknownWarning::TopLevelWrongConfig { key, other_description }]
                    if key == "forge" && *other_description == "project config"
            ),
            "expected the wrong-config warning alone, got {warnings:?}"
        );

        let scoped = "[projects.\"github.com/u/r\".forge]\nhostname = \"ghe.example\"\n";
        assert_eq!(super::migrate_content(scoped, ConfigFileKind::User), "");
        assert_eq!(
            super::migrate_content(content, ConfigFileKind::Project),
            "[forge]\n"
        );

        // In project config the scoped form is left alone, so a file holding
        // both forms reports the deprecation once and keeps `[projects]` for
        // the wrong-config warning.
        let both = format!("{content}\n{scoped}");
        let doc: toml_edit::DocumentMut = both.parse().unwrap();
        assert!(matches!(
            detect_deprecations_from_doc(&doc, ConfigFileKind::Project).as_slice(),
            [DeprecationKind::ForgeHostname]
        ));
        assert_eq!(
            super::migrate_content(&both, ConfigFileKind::Project),
            format!("[forge]\n\n{scoped}")
        );
        let warnings =
            crate::config::collect_unknown_warnings::<crate::config::ProjectConfig>(scoped);
        assert!(
            matches!(
                warnings.as_slice(),
                [crate::config::UnknownWarning::TopLevelWrongConfig { key, .. }]
                    if key == "projects"
            ),
            "expected the wrong-config warning alone, got {warnings:?}"
        );
    }

    #[test]
    fn test_migrate_invalid_toml_returns_unchanged() {
        let content = "this is [not valid {toml";
        let result = migrate_content(content);
        assert_eq!(result, content, "Invalid TOML should be returned unchanged");
    }

    /// The three outcomes the block renderer has to keep apart: identical
    /// content, changed content, and (covered by the integration tests that
    /// break `git diff`) a failure. Before #4118 a failure rendered as the
    /// first of these.
    #[test]
    fn test_migration_diff_block_separates_identical_from_changed() {
        // This test spawns the real `git diff`, and no fixture constructor runs
        // here to latch the floor for it — without this the child reads the
        // developer's own global config, where a single unparsable `diff.*`
        // value turns the first assertion into the failure arm.
        crate::shell_exec::enable_hermetic_test_env();

        let original = "worktree-path = \"../{{ repo }}.{{ branch }}\"\n";
        assert_eq!(
            format_migration_diff_block(original, original, "config.toml"),
            "",
            "identical content renders nothing"
        );

        let block = format_migration_diff_block(
            original,
            "worktree-path = \"../{{ repo }}.{{ branch | sanitize }}\"\n",
            "config.toml",
        );
        assert!(
            block.contains("Proposed diff:") && block.contains("sanitize"),
            "changed content renders the patch, got:\n{block}"
        );
    }

    #[test]
    fn test_format_deprecation_details() {
        crate::shell_exec::enable_hermetic_test_env();

        let content = "[list]\nbranches = true\ntask-timeout-ms = 500\n";
        let info = DeprecationInfo {
            config_path: std::path::PathBuf::from("/tmp/test-config.toml"),
            deprecations: vec![DeprecationKind::ListTaskTimeout],
            kind: ConfigFileKind::User,
            main_worktree_path: None,
        };
        let output = format_deprecation_details(&info, content, &migrate_content(content));
        assert!(
            output.contains("list.task-timeout-ms"),
            "Should mention list.task-timeout-ms in output: {output}"
        );
        assert!(
            output.contains("wt config update"),
            "Should mention wt config update: {output}"
        );
        assert!(
            output.contains("Proposed diff:"),
            "Should render proposed diff: {output}"
        );
    }

    /// Every `pre-create`/`post-create` hook alias renames across every shape
    /// (string, `[table]`, `[[array-of-tables]]`) and keeps the comment above
    /// the key, at the top level and inside `[projects."..."]` entries written
    /// either as tables or inline.
    #[test]
    fn test_migrate_create_hooks_renames_every_shape() {
        let content = r#"# install first
pre-create = "npm install"

[[post-create]]
lint = "cargo clippy"

[projects]
"inline-project" = { post-create = "make" }

[projects."my-project"]
pre-create = "cargo build"

[projects."my-project".post-create]
server = "npm run dev"
"#;
        insta::assert_snapshot!(migrate_content(content), @r#"
        # install first
        pre-start = "npm install"

        [[post-start]]
        lint = "cargo clippy"

        [projects]
        "inline-project" = { post-start = "make" }

        [projects."my-project"]
        pre-start = "cargo build"

        [projects."my-project".post-start]
        server = "npm run dev"
        "#);
    }

    /// When the canonical `-start` key already exists, the migrator leaves the
    /// deprecated `-create` key alone rather than clobbering the user's value.
    #[test]
    fn test_migrate_create_hooks_skips_when_start_exists() {
        let content = r#"pre-create = "old"
pre-start = "new"

[projects."my-project"]
post-create = "old"
post-start = "new"
"#;
        assert_eq!(
            migrate_content(content),
            content,
            "must not clobber an existing canonical key"
        );
    }

    #[test]
    fn test_migrate_list_task_timeout_removes_key() {
        let content = r#"
[list]
branches = true
task-timeout-ms = 500
timeout-ms = 2000
"#;
        let result = migrate_content(content);
        assert!(
            !result.contains("task-timeout-ms"),
            "Should strip task-timeout-ms: {result}"
        );
        assert!(
            result.contains("timeout-ms = 2000") && result.contains("branches"),
            "Should preserve sibling keys: {result}"
        );
    }

    #[test]
    fn test_migrate_list_task_timeout_inline_table() {
        let content = r#"
list = { branches = true, task-timeout-ms = 500 }
"#;
        let result = migrate_content(content);
        assert!(!result.contains("task-timeout-ms"));
        assert!(result.contains("branches"));
    }

    #[test]
    fn test_migrate_leaves_unrelated_inline_project_keys_alone() {
        let content = "[projects]\n\"a/b\" = { worktree-path = \"../{{ branch }}\" }\n\"c/d\" = { list = { task-timeout-ms = 500, branches = true } }\n";
        let result = migrate_content(content);
        assert!(
            result.contains("\"a/b\" = { worktree-path = \"../{{ branch }}\" }"),
            "untouched entry should keep its formatting: {result}"
        );
        assert!(result.contains("branches = true"), "should keep: {result}");
        assert!(
            !result.contains("task-timeout-ms"),
            "should remove: {result}"
        );
    }

    #[test]
    fn test_migrate_leaves_project_entries_that_are_not_tables_alone() {
        for (content, untouched) in [
            (
                "[projects]\n\"a/b\" = \"scalar\"\n[list]\ntask-timeout-ms = 500\n",
                "\"a/b\" = \"scalar\"\n",
            ),
            (
                "[[projects.\"a/b\"]]\ntask-timeout-ms = 500\n[list]\ntask-timeout-ms = 500\n",
                "[[projects.\"a/b\"]]\ntask-timeout-ms = 500\n",
            ),
        ] {
            let result = migrate_content(content);
            assert!(
                result.contains(untouched),
                "the entry should survive unrewritten: {result}"
            );
            assert!(
                !result.contains("[list]\ntask-timeout-ms"),
                "top-level scope should still migrate: {result}"
            );
        }
    }

    #[test]
    fn test_format_deprecation_warnings_all_kinds() {
        let info = DeprecationInfo {
            config_path: std::path::PathBuf::from("/tmp/test-config.toml"),
            deprecations: vec![
                DeprecationKind::ListTaskTimeout,
                DeprecationKind::ForgeHostname,
            ],
            kind: ConfigFileKind::User,
            main_worktree_path: None,
        };
        assert_snapshot!(format_deprecation_warnings(&info).ansi_strip(), @r#"
        ▲ User config: list.task-timeout-ms is no longer used — list.timeout-ms bounds the collect phase
        ▲ User config: forge.hostname is no longer used — the forge CLI finds the host from the remote
        "#);
    }

    #[test]
    fn test_migrate_content_is_no_op_for_canonical_config() {
        let content = r#"
[commit.generation]
command = "llm"

[merge]
ff = true
"#;
        let result = migrate_content(content);
        assert_eq!(result, content);
    }

    #[test]
    fn test_warn_unknown_fields_wrong_config() {
        use crate::config::{ProjectConfig, UnknownWarning, UserConfig, collect_unknown_warnings};

        let warnings =
            collect_unknown_warnings::<ProjectConfig>("[commit.generation]\ncommand = \"llm\"\n");
        assert!(
            matches!(
                warnings.as_slice(),
                [UnknownWarning::NestedWrongConfig { path, other_description }]
                    if path == "commit.generation.command" && *other_description == "user config"
            ),
            "expected one NestedWrongConfig → user config, got {warnings:?}"
        );

        let warnings = collect_unknown_warnings::<UserConfig>("[forge]\nplatform = \"github\"\n");
        assert!(
            matches!(
                warnings.as_slice(),
                [UnknownWarning::TopLevelWrongConfig { key, other_description }]
                    if key == "forge" && *other_description == "project config"
            ),
            "expected one TopLevelWrongConfig → project config, got {warnings:?}"
        );

        let path = std::env::temp_dir().join("test-wrong-config-project.toml");
        warn_unknown_fields::<ProjectConfig>(
            "[commit.generation]\ncommand = \"llm\"\n",
            &path,
            ConfigFileKind::Project,
        );
    }

    #[test]
    fn test_nested_user_only_key_redirects_generally() {
        use crate::config::{ProjectConfig, UnknownWarning, UserConfig, collect_unknown_warnings};

        // `[list]` is a valid *shared* section (project config accepts `url`),
        // but `columns` / `full` are user-config display settings. Placing them
        // in project config redirects to user config rather than reading
        // "unknown field" — the general "valid in the other config" check, not
        // the hard-coded commit.generation list (#3469).
        let warnings = collect_unknown_warnings::<ProjectConfig>(
            "[list]\ncolumns = [\"branch\"]\nfull = true\n",
        );
        assert!(
            warnings.iter().all(|w| matches!(
                w,
                UnknownWarning::NestedWrongConfig { path, other_description }
                    if (path == "list.columns" || path == "list.full")
                        && *other_description == "user config"
            )) && warnings.len() == 2,
            "expected list.columns/list.full → user config, got {warnings:?}"
        );

        // A key unknown in *both* configs stays "unknown field".
        let warnings = collect_unknown_warnings::<ProjectConfig>("[list]\nnonsense-typo = true\n");
        assert!(
            matches!(
                warnings.as_slice(),
                [UnknownWarning::NestedUnknown { path }] if path == "list.nonsense-typo"
            ),
            "expected list.nonsense-typo → unknown, got {warnings:?}"
        );

        // The reverse direction: `url` is project-only, so it redirects to
        // project config when found in user config — no scope-to-repo note
        // there (that only applies to user-config destinations).
        let warnings = collect_unknown_warnings::<UserConfig>("[list]\nurl = \"x\"\n");
        assert!(
            matches!(
                warnings.as_slice(),
                [UnknownWarning::NestedWrongConfig { path, other_description }]
                    if path == "list.url" && *other_description == "project config"
            ),
            "expected list.url → project config, got {warnings:?}"
        );
    }

    #[test]
    fn test_scope_to_repo_note_destinations() {
        // Toward user config, the note fires for any misplaced key whose
        // top-level segment is a `[projects."<id>"]` field.
        assert!(scope_to_repo_note("user config", "list.columns").is_some());
        assert!(scope_to_repo_note("user config", "worktree-path").is_some());

        // Toward project config, only a whole top-level table (`forge`) earns
        // it: the projects-entry `list` is the user type, which has no `url`,
        // so that advice would be wrong.
        assert!(scope_to_repo_note("project config", "forge").is_some());
        assert!(scope_to_repo_note("project config", "list.url").is_none());
        assert!(scope_to_repo_note("project config", "forge.platform").is_none());

        // Root-only user scalars have no `[projects."<id>"]` form, so following
        // the note would just yield a fresh "unknown field" — no note.
        assert!(scope_to_repo_note("user config", "skip-shell-integration-prompt").is_none());
        assert!(scope_to_repo_note("user config", "skip-commit-generation-prompt").is_none());

        // It reaches the rendered load-warning for a user-config redirect...
        let note = "to scope it to this repo";
        let msg = format_load_warning(
            "Project config",
            &crate::config::UnknownWarning::NestedWrongConfig {
                path: "list.columns".to_string(),
                other_description: "user config",
            },
        );
        assert!(
            msg.contains(note),
            "user-config redirect should carry note: {msg}"
        );

        // ...but not a project-config redirect.
        let msg = format_load_warning(
            "User config",
            &crate::config::UnknownWarning::NestedWrongConfig {
                path: "list.url".to_string(),
                other_description: "project config",
            },
        );
        assert!(
            !msg.contains(note),
            "project-config redirect should not carry note: {msg}"
        );

        // ...and not a misplaced root-only user scalar, even though its
        // destination is user config.
        let msg = format_load_warning(
            "Project config",
            &crate::config::UnknownWarning::TopLevelWrongConfig {
                key: "skip-shell-integration-prompt".to_string(),
                other_description: "user config",
            },
        );
        assert!(
            !msg.contains(note),
            "root-only user scalar should not carry note: {msg}"
        );
    }

    /// Every `DEPRECATION_RULES` row's migration fires on one config, pinning
    /// cross-rule interactions the per-rule tests can't see.
    #[test]
    fn snapshot_migrate_all_rules_combined() {
        let content = r#"pre-create = "npm install"

[list]
branches = true
task-timeout-ms = 500

[forge]
platform = "github"
hostname = "ghe.example"

[post-create]
server = "npm run dev"
"#;
        let migrated = compute_migrated_content(content);
        assert_eq!(
            compute_migrated_content(&migrated),
            migrated,
            "migration must be idempotent"
        );
        let remaining = detect_deprecations(&migrated);
        assert!(
            remaining.is_empty(),
            "applying the update must silence every warning; got {remaining:?}"
        );
        insta::assert_snapshot!(migration_diff(content, &migrated));
    }
}
