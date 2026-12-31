use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

use anstyle::Style;
use fs2::FileExt;
use worktrunk::path::format_path_for_display;
use worktrunk::shell::{self, Shell};
use worktrunk::styling::{
    INFO_SYMBOL, SUCCESS_SYMBOL, eprintln, format_bash_with_gutter, format_toml,
    format_with_gutter, hint_message, println, prompt_message, warning_message,
};
use worktrunk::utils::{write_atomically, write_new_atomically};

use crate::output::prompt::{PromptResponse, prompt_yes_no_preview};
use crate::output::shell_integration::shell_extension_label;

pub struct ConfigureResult {
    pub shell: Shell,
    pub path: PathBuf,
    pub action: ConfigAction,
    pub config_line: String,
    /// Fish/nushell wrapper contents the preview saw; `None` means the file
    /// did not exist (and is unused for rc-file shells, which append under a
    /// lock). The apply step writes only over this exact state.
    wrapper_preimage: Option<Vec<u8>>,
}

pub struct UninstallResult {
    pub shell: Shell,
    pub path: PathBuf,
    /// Path that replaces this one (for deprecated location cleanup)
    pub superseded_by: Option<PathBuf>,
    /// The lines the action applies to, for a file worktrunk edits in place
    /// (the bash/zsh/PowerShell rc files, which are the user's).
    ///
    /// Shown before removal and again after, so no line leaves a user's rc file
    /// unseen: detection is a heuristic, and `wt config shell uninstall` is the
    /// one command that acts on it destructively. Empty for the fish/nushell
    /// wrappers, whole files worktrunk owns and the path already names.
    pub matched_lines: Vec<String>,
    preimage: UninstallPreimage,
}

pub struct UninstallScanResult {
    pub results: Vec<UninstallResult>,
    pub completion_results: Vec<UninstallResult>,
    /// Manually added or user-modified integration lines found in rc files that
    /// `uninstall` left untouched (not written by `wt config shell install`).
    pub skipped_manual: Vec<(Shell, PathBuf, Vec<String>)>,
    /// Shell extensions not found (bash/zsh show as "integration", fish as "shell extension")
    pub not_found: Vec<(Shell, PathBuf)>,
    /// Completion files not found (only fish has separate completion files)
    pub completion_not_found: Vec<(Shell, PathBuf)>,
}

enum UninstallPreimage {
    WholeFile(Vec<u8>),
    RcLines(Vec<String>),
}

impl UninstallResult {
    fn apply(mut self) -> Result<Option<Self>, String> {
        let changed = match &self.preimage {
            UninstallPreimage::WholeFile(expected) => remove_config_file(&self.path, expected)?,
            UninstallPreimage::RcLines(lines) => {
                self.matched_lines = uninstall_previewed_lines(&self.path, lines)?;
                !self.matched_lines.is_empty()
            }
        };
        Ok(changed.then_some(self))
    }
}

impl UninstallScanResult {
    fn apply(mut self) -> Result<Self, String> {
        let apply = |results: Vec<UninstallResult>| {
            let mut applied = Vec::new();
            let mut not_found = Vec::new();
            for result in results {
                let missing = (result.shell, result.path.clone());
                match result.apply()? {
                    Some(result) => applied.push(result),
                    None => not_found.push(missing),
                }
            }
            Ok::<_, String>((applied, not_found))
        };
        let (results, not_found) = apply(self.results)?;
        self.results = results;
        self.not_found.extend(not_found);
        let (completion_results, completion_not_found) = apply(self.completion_results)?;
        self.completion_results = completion_results;
        self.completion_not_found.extend(completion_not_found);

        Ok(self)
    }
}

fn remove_config_file(path: &Path, expected: &[u8]) -> Result<bool, String> {
    match fs::read(path) {
        Ok(current) if current != expected => Err(format!(
            "Shell integration changed after preview @ {}; run the command again",
            format_path_for_display(path)
        )),
        Ok(_) => match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!(
                "Failed to remove {}: {error}",
                format_path_for_display(path)
            )),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "Failed to verify shell integration @ {}: {error}",
            format_path_for_display(path)
        )),
    }
}

pub struct ScanResult {
    pub configured: Vec<ConfigureResult>,
    pub completion_results: Vec<CompletionResult>,
    pub skipped: Vec<(Shell, PathBuf)>, // Shell + first path that was checked
    pub failures: Vec<String>,
    /// Zsh was configured but compinit is missing (completions won't work without it)
    pub zsh_needs_compinit: bool,
    /// Legacy/stranded files cleaned up during install, paired with the shell
    /// they belong to so the display can name the canonical replacement.
    /// Covers the fish `conf.d/wt.fish` → `functions/wt.fish` migration (#566)
    /// and the nushell `<config-dir>/vendor/autoload` → `<data-dir>/vendor/autoload`
    /// move (#2878).
    pub legacy_cleanups: Vec<(Shell, PathBuf)>,
}

pub struct CompletionResult {
    pub shell: Shell,
    pub path: PathBuf,
    pub action: ConfigAction,
    /// Exact preview-time contents; `None` means the file did not exist.
    preimage: Option<Vec<u8>>,
}

#[derive(Debug, PartialEq)]
pub enum ConfigAction {
    Added,
    AlreadyExists,
    Created,
    WouldAdd,
    WouldCreate,
}

impl ConfigAction {
    pub fn description(&self) -> &str {
        match self {
            ConfigAction::Added => "Added",
            ConfigAction::AlreadyExists => "Already configured",
            ConfigAction::Created => "Created",
            ConfigAction::WouldAdd => "Will add",
            ConfigAction::WouldCreate => "Will create",
        }
    }

    /// Returns the appropriate symbol for this action
    pub fn symbol(&self) -> &'static str {
        match self {
            ConfigAction::Added | ConfigAction::Created => SUCCESS_SYMBOL,
            ConfigAction::AlreadyExists => INFO_SYMBOL,
            ConfigAction::WouldAdd | ConfigAction::WouldCreate => INFO_SYMBOL,
        }
    }
}

/// The header comment every wrapper template worktrunk has shipped opens with,
/// and which a user's own `wt.fish` / `wt.nu` would not open with.
const WRAPPER_MARKER: &str = "# worktrunk shell integration for";

/// The header every fish completion file worktrunk has shipped opens with.
const COMPLETION_MARKER: &str = "# worktrunk completions for";

/// Whether a fish completion file is one worktrunk generated: it opens with
/// [`COMPLETION_MARKER`].
fn is_worktrunk_completion_content(content: &str) -> bool {
    content.starts_with(COMPLETION_MARKER)
}

/// Whether a whole file is one worktrunk generated, and so is worktrunk's to
/// delete during `uninstall` or legacy-location cleanup in `install`.
///
/// The answer is independent of the binary name embedded in the file, so a
/// wrapper installed as `wt.fish`, `git-wt.fish`, or `git-wt.nu` is recognized
/// the same way. Every wrapper template worktrunk renders opens with the header,
/// so that answers first. The fallback covers the legacy `conf.d/{cmd}.fish`,
/// which predates the templates and holds nothing but the `install`-written init
/// line: a file qualifies only when every non-blank, non-comment line is an
/// installer-generated Fish line.
///
/// The directories walked are the user's, so the question is asked of every
/// line rather than of the file as a blob. A user's own `wt.fish` that runs
/// `wt config shell init` amid other code — or merely mentions it in a comment
/// — survives; a whole-file substring test would delete it.
fn is_worktrunk_managed_content(content: &str) -> bool {
    if content.starts_with(WRAPPER_MARKER) {
        return true;
    }
    let code_lines = fish_code_lines(content);
    !code_lines.is_empty()
        && code_lines
            .into_iter()
            .all(|line| shell::is_shell_integration_line_for_uninstall(line, Shell::Fish))
}

/// Preview or remove a legacy wrapper file if its contents are worktrunk-managed.
fn clean_legacy_file(shell: Shell, path: PathBuf, dry_run: bool) -> Option<(Shell, PathBuf)> {
    if !fs::read_to_string(&path).is_ok_and(|content| is_worktrunk_managed_content(&content)) {
        return None;
    }

    if dry_run {
        return Some((shell, path));
    }

    match fs::remove_file(&path) {
        Ok(()) => Some((shell, path)),
        Err(e) => {
            // Warn but don't fail - the new integration will still work
            eprintln!(
                "{}",
                warning_message(color_print::cformat!(
                    "Failed to remove deprecated <bold>{}</>: {e}",
                    format_path_for_display(&path)
                ))
            );
            None
        }
    }
}

/// Take back the fish wrapper's legacy `conf.d` location after installing to
/// `functions/`.
///
/// Fish integration used to install to `~/.config/fish/conf.d/{cmd}.fish`,
/// which loads before Homebrew's PATH setup in `config.fish` (issue #566);
/// installs now write `functions/{cmd}.fish`, autoloaded on first use.
///
/// Only removes the file when [`is_worktrunk_managed_content`] confirms
/// worktrunk wrote it, so a user-authored `conf.d/{cmd}.fish` is preserved.
///
/// With `dry_run`, the same detection runs but nothing is removed — the returned
/// paths are what a real run *would* delete, so a preview and the confirmation
/// prompt can name them before the user consents (issue #3644).
///
/// Returns the paths of files that were cleaned up, each paired with `Shell::Fish`.
fn cleanup_legacy_fish_conf_d(
    configured: &[ConfigureResult],
    cmd: &str,
    dry_run: bool,
) -> Vec<(Shell, PathBuf)> {
    if !configured.iter().any(|r| r.shell == Shell::Fish) {
        return Vec::new();
    }

    Shell::legacy_fish_conf_d_path(cmd)
        .ok()
        .and_then(|legacy_path| clean_legacy_file(Shell::Fish, legacy_path, dry_run))
        .into_iter()
        .collect()
}

/// Clean up Nushell wrapper files stranded at legacy autoload locations.
///
/// Older worktrunk installed the wrapper under `<config-dir>/vendor/autoload`,
/// which Nushell never autoloads (issue #2878). After installing to the correct
/// vendor-autoload dir (`<data-dir>/vendor/autoload`), this removes any
/// worktrunk-managed wrapper left at the other candidate paths.
///
/// Only removes a file when [`is_worktrunk_managed_content`] confirms worktrunk
/// wrote it, so a user-authored `{cmd}.nu` is preserved.
///
/// With `dry_run`, the same detection runs but nothing is removed — the returned
/// paths are what a real run *would* delete, so a preview and the confirmation
/// prompt can name them before the user consents (issue #3644).
///
/// Returns the paths removed, each paired with `Shell::Nushell`.
fn cleanup_stranded_nushell(
    configured: &[ConfigureResult],
    cmd: &str,
    dry_run: bool,
) -> Vec<(Shell, PathBuf)> {
    // Only act if nushell was part of this install.
    let Some(nu_result) = configured.iter().find(|r| r.shell == Shell::Nushell) else {
        return Vec::new();
    };
    // The canonical write target — never remove this one.
    let canonical = &nu_result.path;

    Shell::Nushell
        .config_paths(cmd)
        .into_iter()
        .flatten()
        .filter(|path| path != canonical)
        .filter_map(|path| clean_legacy_file(Shell::Nushell, path, dry_run))
        .collect()
}

/// Both legacy-location cleanups for one install, as one list.
///
/// With `dry_run`, detects the files a real install would remove without
/// removing them, so a `--dry-run` preview and the install confirmation can name
/// the deletions before they happen (issue #3644). With `dry_run` false, removes
/// them and returns what was removed.
pub(crate) fn collect_legacy_cleanups(
    configured: &[ConfigureResult],
    cmd: &str,
    dry_run: bool,
) -> Vec<(Shell, PathBuf)> {
    let mut cleanups = cleanup_legacy_fish_conf_d(configured, cmd, dry_run);
    cleanups.extend(cleanup_stranded_nushell(configured, cmd, dry_run));
    cleanups
}

pub fn handle_configure_shell(
    shell_filter: Option<Shell>,
    skip_confirmation: bool,
    dry_run: bool,
    cmd: String,
) -> Result<ScanResult, String> {
    shell::validate_shell_command_name(&cmd)?;

    // First, do a dry-run to see what would be changed
    let mut preview = scan_shell_configs_inner(shell_filter, true, &cmd, true, &[])?;
    preview.completion_results = preview_shell_completions(&preview.configured, &cmd)?;

    // If nothing to do, return early
    if preview.configured.is_empty() {
        return Ok(preview);
    }

    let needs_changes = install_changes_needed(&preview);

    // Detect (without removing) the legacy files a real install would delete, so
    // both the --dry-run preview and the confirmation prompt can name them before
    // the user consents — the removal is destructive and used to happen unpreviewed
    // (issue #3644).
    let legacy_preview = collect_legacy_cleanups(&preview.configured, &cmd, true);

    // For --dry-run, show preview and return without modifying anything
    if dry_run {
        let preview_text = show_install_preview(
            &preview.configured,
            &preview.completion_results,
            &legacy_preview,
            &cmd,
        );
        if !preview_text.is_empty() {
            println!("{preview_text}");
        }
        preview.legacy_cleanups = legacy_preview;
        return Ok(preview);
    }

    if !needs_changes && legacy_preview.is_empty() {
        return Ok(preview);
    }

    let prompt = if needs_changes {
        "Install shell integration?"
    } else {
        "Remove deprecated shell integration files?"
    };
    if !skip_confirmation
        && !prompt_for_install(
            &preview.configured,
            &preview.completion_results,
            &legacy_preview,
            &cmd,
            prompt,
        )?
    {
        return Err("Cancelled by user".to_string());
    }

    apply_confirmed_shell_config(preview, shell_filter, &cmd)
}

fn install_changes_needed(scan: &ScanResult) -> bool {
    scan.configured
        .iter()
        .any(|result| !matches!(result.action, ConfigAction::AlreadyExists))
        || scan
            .completion_results
            .iter()
            .any(|result| !matches!(result.action, ConfigAction::AlreadyExists))
}

/// Apply a shell configuration plan that has already been confirmed.
pub(crate) fn apply_confirmed_shell_config(
    mut preview: ScanResult,
    shell_filter: Option<Shell>,
    cmd: &str,
) -> Result<ScanResult, String> {
    if !install_changes_needed(&preview) {
        preview.legacy_cleanups = collect_legacy_cleanups(&preview.configured, cmd, false);
        return Ok(preview);
    }

    let mut result = scan_shell_configs_inner(shell_filter, false, cmd, true, &preview.configured)?;
    result.completion_results =
        apply_shell_completions(preview.completion_results, &result.configured, cmd)?;

    // Zsh completions require compinit to be enabled. Unlike bash/fish, zsh doesn't
    // enable its completion system by default - users must explicitly call compinit.
    // We detect this and return a flag so the caller can show an appropriate advisory.
    //
    // We only check this during `install`, not `init`, because:
    // - `init` outputs a script that gets eval'd - advisory would pollute that
    // - `install` is the user-facing command where hints are appropriate
    //
    // We check when:
    // - User explicitly runs `install zsh` (they clearly want zsh integration)
    // - User runs `install` (all shells) AND their current shell (process
    //   tree, falling back to $SHELL) is zsh (they use zsh daily)
    //
    // We skip if:
    // - User runs `install` but their current shell is bash/fish (they may be
    //   configuring zsh for occasional use; don't nag about their non-primary
    //   shell)
    // - Zsh was already configured (AlreadyExists) - they've seen this before
    let zsh_was_configured = result
        .configured
        .iter()
        .any(|r| r.shell == Shell::Zsh && !matches!(r.action, ConfigAction::AlreadyExists));
    let should_check_compinit = zsh_was_configured
        && (shell_filter == Some(Shell::Zsh)
            || (shell_filter.is_none() && shell::current_shell() == Some(Shell::Zsh)));

    // Probe a normal interactive zsh (global + user startup files) to check if
    // compinit is enabled in the session the freshly installed wrapper enters.
    // Only flag if we positively detect it's missing (Some(false)).
    // If detection fails (None), stay silent - we can't be sure.
    let zsh_needs_compinit = should_check_compinit
        && shell::probe_zsh_compdef(shell::ZshStartupScope::GlobalAndUser) == Some(false);

    // Clean up legacy fish conf.d file if we just installed to functions/
    // (issue #566), plus any nushell wrapper stranded at a legacy autoload
    // location (issue #2878). The confirmation above listed these removals
    // (issue #3644).
    result.zsh_needs_compinit = zsh_needs_compinit;
    result.legacy_cleanups = collect_legacy_cleanups(&result.configured, cmd, false);
    Ok(result)
}

/// Check if we should auto-configure PowerShell profiles.
///
/// **Non-Windows:** PowerShell Core sets PSModulePath, which we use to detect
/// PowerShell sessions. This is reliable because PowerShell must be explicitly
/// installed on these platforms.
///
/// **Windows:** We check that `SHELL` is NOT set. The `SHELL` env var is set by
/// Git Bash, MSYS2, and Cygwin, but NOT by cmd.exe or PowerShell. When `SHELL`
/// is absent on Windows, the user is likely in a Windows-native shell (cmd or
/// PowerShell), so we auto-configure both PowerShell profiles. This avoids the
/// PSModulePath false-positive issue (issue #885) while still supporting
/// PowerShell users who haven't created a profile yet.
fn should_auto_configure_powershell() -> bool {
    // Allow tests to override detection (set via Command::env() in integration tests)
    if let Ok(val) = std::env::var("WORKTRUNK_TEST_POWERSHELL_ENV") {
        return val == "1";
    }

    #[cfg(windows)]
    {
        // On Windows, SHELL is set by Git Bash/MSYS2/Cygwin but not by cmd/PowerShell.
        // If SHELL is absent, we're likely in a Windows-native shell.
        std::env::var_os("SHELL").is_none()
    }

    #[cfg(not(windows))]
    {
        // On non-Windows, PSModulePath reliably indicates PowerShell Core
        std::env::var_os("PSModulePath").is_some()
    }
}

/// Read or apply shell integration files. Completion planning belongs to the
/// installation flow so a completion error cannot hide integration status.
pub fn scan_shell_configs(
    shell_filter: Option<Shell>,
    dry_run: bool,
    cmd: &str,
) -> Result<ScanResult, String> {
    scan_shell_configs_inner(shell_filter, dry_run, cmd, false, &[])
}

/// Preview an install while retaining rc-file failures so other shells can be offered.
pub(crate) fn preview_shell_configs_for_install(cmd: &str) -> Result<ScanResult, String> {
    scan_shell_configs_inner(None, true, cmd, true, &[])
}

/// `previewed` is the confirmed plan an apply-time scan writes against; it is
/// empty for previews.
fn scan_shell_configs_inner(
    shell_filter: Option<Shell>,
    dry_run: bool,
    cmd: &str,
    continue_on_error: bool,
    previewed: &[ConfigureResult],
) -> Result<ScanResult, String> {
    shell::validate_shell_command_name(cmd)?;

    // Iterate every supported shell. Shells the user doesn't have are filtered
    // out of the Skipped output by `is_installed()` below, matching how
    // bash/zsh/fish/nushell are handled.
    let default_shells = Shell::all();

    // Detect whether the user is *running in* PowerShell or Nushell right now.
    // This unlocks `allow_create` so we'll write a profile/autoload file even
    // when none exists — needed because PowerShell users may not have a profile
    // (issue #885) and Nushell's vendor/autoload was introduced in 0.96.0.
    // - PowerShell (non-Windows): PSModulePath set
    // - PowerShell (Windows): SHELL absent (Git Bash/MSYS2/Cygwin set it)
    // - Nushell: `nu` on PATH
    let in_powershell_env = should_auto_configure_powershell();
    let nushell_available = Shell::Nushell.is_installed();

    let shells = shell_filter.map_or(default_shells, |shell| vec![shell]);

    let mut results = Vec::new();
    let mut skipped = Vec::new();
    let mut failures = Vec::new();

    for shell in shells {
        let paths = shell
            .config_paths(cmd)
            .map_err(|e| format!("Failed to get config paths for {shell}: {e}"))?;

        // Find the first existing config file
        let target_path = paths.iter().find(|p| p.exists());

        // For Fish/Nushell, also check if any candidate's parent directory exists
        // since we create the file there rather than modifying an existing one
        let has_config_location = if shell.is_wrapper_based() {
            paths.iter().any(|p| p.parent().is_some_and(|d| d.exists())) || target_path.is_some()
        } else {
            target_path.is_some()
        };

        // Auto-configure shells when we detect them on the system, even if their
        // config directory doesn't exist yet:
        // - PowerShell: profile may not exist (issue #885)
        // - Nushell: vendor/autoload/ may not exist (introduced in nushell v0.96.0)
        let in_detected_shell = (matches!(shell, Shell::PowerShell) && in_powershell_env)
            || (matches!(shell, Shell::Nushell) && nushell_available);

        // A worktrunk wrapper still at fish's deprecated conf.d path says fish
        // is configured, just at the old path — so the install migrates it even
        // though `~/.config/fish/functions` doesn't exist yet. Without this,
        // fish lands in `skipped` and a bare `wt config shell install` leaves
        // the deprecated wrapper running, which is the command `wt config show`
        // points users at. The write target stays the canonical functions path,
        // and `cleanup_legacy_fish_conf_d` removes the old file afterwards.
        let has_deprecated_wrapper = matches!(shell, Shell::Fish)
            && Shell::legacy_fish_conf_d_path(cmd).is_ok_and(|path| path.exists());

        // Write a config file the user doesn't have yet when they named this
        // shell, when we're running in it, or when it's already configured at a
        // deprecated path this install migrates.
        let allow_create = shell_filter.is_some() || in_detected_shell || has_deprecated_wrapper;

        // Plus: configure whenever the config file or its directory is there.
        let should_configure = allow_create || has_config_location;

        if should_configure {
            // Wrapper-based shells (Fish, Nushell) always write to the canonical
            // location (`paths.first()`), never to whichever candidate happens to
            // exist. For Nushell that matters: a wrapper stranded at a legacy
            // `<config-dir>/vendor/autoload` path (issue #2878) must not become
            // the write target — install writes the correct vendor-autoload path
            // and `cleanup_stranded_nushell` removes the stale copy. Eval-based
            // shells keep using the first existing config file.
            let path = if shell.is_wrapper_based() {
                paths.first()
            } else {
                target_path.or_else(|| paths.first())
            };
            if let Some(path) = path {
                let planned = previewed
                    .iter()
                    .find(|entry| entry.shell == shell && entry.path == *path);
                match configure_shell_file(shell, path, dry_run, allow_create, cmd, planned) {
                    Ok(Some(result)) => results.push(result),
                    Ok(None) => {} // No action needed
                    Err(e) => {
                        let message = format!("Failed to configure {shell}: {e}");
                        if !continue_on_error {
                            return Err(message);
                        }
                        failures.push(message);
                    }
                }
            }
        } else if shell_filter.is_none() && shell.is_installed() {
            // Track skipped shells (only when not explicitly filtering, and only
            // when the shell binary is on PATH — otherwise the user almost
            // certainly doesn't use this shell and the entry is just clutter).
            // For Fish/Nushell, we check for parent directory; for others, the config file
            let skipped_path = if shell.is_wrapper_based() {
                paths
                    .first()
                    .and_then(|p| p.parent())
                    .map(|p| p.to_path_buf())
            } else {
                paths.first().cloned()
            };
            if let Some(path) = skipped_path {
                skipped.push((shell, path));
            }
        }
    }

    Ok(ScanResult {
        configured: results,
        completion_results: Vec::new(),
        skipped,
        failures,
        zsh_needs_compinit: false,   // Caller handles compinit detection
        legacy_cleanups: Vec::new(), // Caller handles legacy cleanup
    })
}

fn configure_shell_file(
    shell: Shell,
    path: &Path,
    dry_run: bool,
    allow_create: bool,
    cmd: &str,
    planned: Option<&ConfigureResult>,
) -> Result<Option<ConfigureResult>, String> {
    // The line we write to the config file (also used for display)
    let config_line = shell.config_line(cmd);

    // For Fish and Nushell, we write the full wrapper to a file that gets autoloaded.
    // This allows updates to worktrunk to automatically provide the latest wrapper logic
    // without requiring reinstall.
    if shell.is_wrapper_based() {
        let init = shell::ShellInit::with_prefix(shell, cmd.to_string());
        let wrapper = if matches!(shell, Shell::Fish) {
            init.generate_fish_wrapper()
                .map_err(|e| format!("Failed to generate fish wrapper: {e}"))?
        } else {
            init.generate()
                .map_err(|e| format!("Failed to generate nushell wrapper: {e}"))?
        };
        return configure_wrapper_file(
            shell,
            path,
            &wrapper,
            dry_run,
            allow_create,
            &config_line,
            planned,
        );
    }

    // For other shells, check if file exists
    if path.exists() {
        // Read the file and check if our integration already exists. Do this
        // read-only first so an already-configured read-only rc file succeeds.
        let content = fs::read(path)
            .map_err(|e| format!("Failed to read {}: {}", format_path_for_display(path), e))?;

        if contains_shell_integration(&content, path, shell, cmd)? {
            return Ok(Some(ConfigureResult {
                shell,
                path: path.to_path_buf(),
                action: ConfigAction::AlreadyExists,
                config_line,
                wrapper_preimage: None,
            }));
        }

        // Line doesn't exist, add it
        if dry_run {
            return Ok(Some(ConfigureResult {
                shell,
                path: path.to_path_buf(),
                action: ConfigAction::WouldAdd,
                config_line,
                wrapper_preimage: None,
            }));
        }

        // Append through one open file handle. Replacing an rc file from the
        // snapshot above would discard edits made in the meantime and would
        // also sever hard links and file metadata that belong to the user.
        let mut file = open_locked_rc_file(path)?;
        let action =
            append_shell_integration_if_missing(&mut file, path, shell, cmd, &config_line)?;

        Ok(Some(ConfigureResult {
            shell,
            path: path.to_path_buf(),
            action,
            config_line,
            wrapper_preimage: None,
        }))
    } else {
        // File doesn't exist
        // Only create if allowed (explicitly targeting this shell or detected environment)
        if allow_create {
            if dry_run {
                return Ok(Some(ConfigureResult {
                    shell,
                    path: path.to_path_buf(),
                    action: ConfigAction::WouldCreate,
                    config_line,
                    wrapper_preimage: None,
                }));
            }

            // Create parent directories if they don't exist
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!(
                        "Failed to create directory {}: {}",
                        format_path_for_display(parent),
                        e
                    )
                })?;
            }

            // Another process may create the rc file after the existence check.
            // Fail in that case so its contents survive and a rerun can append.
            write_new_atomically(path, &format!("{}\n", config_line))
                .map_err(|e| format_new_rc_error(path, &e))?;

            Ok(Some(ConfigureResult {
                shell,
                path: path.to_path_buf(),
                action: ConfigAction::Created,
                config_line,
                wrapper_preimage: None,
            }))
        } else {
            // Don't create config files for shells the user might not use
            Ok(None)
        }
    }
}

fn format_new_rc_error(path: &Path, error: &io::Error) -> String {
    let display_path = format_path_for_display(path);
    if error.kind() == io::ErrorKind::AlreadyExists {
        if path.is_symlink() && !path.exists() {
            return format!(
                "Failed to create {display_path}: path is a dangling symlink; restore its target or remove the link, then rerun"
            );
        }
        return format!(
            "Failed to create {display_path}: another process created it first; rerun to append"
        );
    }
    format!("Failed to write to {display_path}: {error}")
}

fn open_locked_rc_file(path: &Path) -> Result<fs::File, String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .append(true)
        .open(path)
        .map_err(|e| {
            format!(
                "Failed to open {} for writing: {}",
                format_path_for_display(path),
                e
            )
        })?;
    file.lock_exclusive().map_err(|e| {
        format!(
            "Failed to lock {} for writing: {}",
            format_path_for_display(path),
            e
        )
    })?;
    Ok(file)
}

/// Recheck an open rc file and append the integration line if it is still absent.
///
/// The caller holds the file's exclusive lock. Re-reading through the same
/// append-mode handle includes changes made after the preliminary read without
/// replacing unrelated bytes or the file's inode.
fn append_shell_integration_if_missing(
    file: &mut fs::File,
    path: &Path,
    shell: Shell,
    cmd: &str,
    config_line: &str,
) -> Result<ConfigAction, String> {
    file.rewind()
        .map_err(|e| format!("Failed to read {}: {}", format_path_for_display(path), e))?;
    let mut current_content = Vec::new();
    file.read_to_end(&mut current_content)
        .map_err(|e| format!("Failed to read {}: {}", format_path_for_display(path), e))?;
    if contains_shell_integration(&current_content, path, shell, cmd)? {
        return Ok(ConfigAction::AlreadyExists);
    }

    // Add a blank line before config, then the config line with its own newline.
    // A failed append may leave part of this Worktrunk-owned line behind; never
    // truncate the user-owned file in an attempt to roll it back.
    let addition = format!("\n{config_line}\n");
    file.write_all(addition.as_bytes()).map_err(|e| {
        format!(
            "Failed to write to {}: {}",
            format_path_for_display(path),
            e
        )
    })?;
    Ok(ConfigAction::Added)
}

fn contains_shell_integration(
    content: &[u8],
    path: &Path,
    shell: Shell,
    cmd: &str,
) -> Result<bool, String> {
    if content.starts_with(&[0xff, 0xfe]) || content.starts_with(&[0xfe, 0xff]) {
        return Err(format!(
            "{} is not UTF-8 (looks like UTF-16); re-save it as UTF-8 to configure {shell}",
            format_path_for_display(path)
        ));
    }
    // Check for the canonical line and older/manual forms for this shell.
    for line in content.split(|byte| *byte == b'\n') {
        let line = std::str::from_utf8(line).map_err(|e| {
            format!(
                "Failed to read line from {}: {e}",
                format_path_for_display(path)
            )
        })?;
        if shell::shell_integration(line, cmd) == Some(shell) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Extract non-comment, non-blank lines from fish/nushell source.
///
/// Install compares wrapper code lines so it detects existing installations even
/// when comment text has changed between versions (e.g. updated documentation
/// URLs); uninstall classifies a headerless file by whether its code lines are
/// all integration lines.
fn fish_code_lines(source: &str) -> Vec<&str> {
    source
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

/// Write the autoloaded wrapper: fish's `functions/{cmd}.fish`, nushell's
/// `vendor/autoload/{cmd}.nu`.
///
/// The path is named after the command being installed, so it names the file
/// worktrunk owns and an existing one there is replaced whole. The read below
/// only separates "already installed" from "needs writing"; ownership is read
/// out of a file's contents in one place only, `is_worktrunk_managed_content`.
///
/// An apply-time call with a `planned` preview entry writes only what the user
/// confirmed: a wrapper previewed as already installed is left alone, and any
/// other write requires the file to still match the previewed contents, so a
/// wrapper created or edited while the prompt waited survives.
fn configure_wrapper_file(
    shell: Shell,
    path: &Path,
    content: &str,
    dry_run: bool,
    allow_create: bool,
    config_line: &str,
    planned: Option<&ConfigureResult>,
) -> Result<Option<ConfigureResult>, String> {
    // For Fish and Nushell, we write the full wrapper to a file that gets autoloaded.
    // - Fish: functions/{cmd}.fish is autoloaded on first invocation
    // - Nushell: vendor/autoload/{cmd}.nu is autoloaded automatically at startup
    let result = |action, wrapper_preimage| {
        Ok(Some(ConfigureResult {
            shell,
            path: path.to_path_buf(),
            action,
            config_line: config_line.to_string(),
            wrapper_preimage,
        }))
    };

    if !dry_run && let Some(planned) = planned {
        if matches!(planned.action, ConfigAction::AlreadyExists) {
            // No write was previewed, so a concurrent change wins.
            return result(ConfigAction::AlreadyExists, None);
        }
        verify_preimage(
            path,
            planned.wrapper_preimage.as_deref(),
            "Shell integration",
        )?;
    }

    // An unreadable path counts as present with unknown contents: the preview
    // offers to replace it, and the apply step's verification rejects it.
    let existing = fs::read(path).ok();
    let exists = existing.is_some() || path.exists();

    // Compare only non-comment lines so that comment changes (e.g. updated
    // URLs) don't cause existing installations to appear unconfigured.
    if let Some(existing_content) = existing
        .as_deref()
        .and_then(|b| std::str::from_utf8(b).ok())
        && fish_code_lines(existing_content) == fish_code_lines(content)
    {
        return result(ConfigAction::AlreadyExists, existing);
    }

    // File doesn't exist or doesn't have our integration
    // For Fish/Nushell, create if parent directory exists or if explicitly allowed
    // This is different from other shells because these use autoload directories
    // which may exist even if the specific wrapper file doesn't
    if !allow_create && !exists && !path.parent().is_some_and(|p| p.exists()) {
        return Ok(None);
    }

    if dry_run {
        // Fish/Nushell write the complete file - use WouldAdd if file exists, WouldCreate if new
        let action = if exists {
            ConfigAction::WouldAdd
        } else {
            ConfigAction::WouldCreate
        };
        return result(action, existing);
    }

    // Create parent directories if they don't exist
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "Failed to create directory {}: {e}",
                format_path_for_display(parent)
            )
        })?;
    }

    // Write the complete wrapper file. A file that was absent must still be
    // absent at the rename, so a wrapper created meanwhile is kept.
    let wrapper = format!("{content}\n");
    let written = if exists {
        write_atomically(path, &wrapper)
    } else {
        write_new_atomically(path, &wrapper)
    };
    written.map_err(|e| format_wrapper_write_error(path, &e))?;

    result(ConfigAction::Created, None)
}

fn format_wrapper_write_error(path: &Path, error: &io::Error) -> String {
    let display_path = format_path_for_display(path);
    if error.kind() == io::ErrorKind::AlreadyExists {
        if path.is_symlink() && !path.exists() {
            return format!(
                "Failed to create {display_path}: path is a dangling symlink; restore its target or remove the link, then rerun"
            );
        }
        return format!(
            "Shell integration changed after preview @ {display_path}; run the command again"
        );
    }
    format!("Failed to write {display_path}: {error}")
}

/// Format what will be installed (shell extensions and completions) and what
/// legacy files will be removed to make way for them.
///
/// Returns the preview as a string (no trailing newline); the caller picks the
/// sink. `--dry-run` is the command's answer, so it prints to stdout; the
/// interactive `?` re-preview during the install prompt is mid-prompt narration,
/// so it prints to stderr. See /writing-user-outputs.
///
/// `legacy_cleanups` are the deprecated wrapper files a real install would
/// delete (fish `conf.d`, stranded nushell autoload). Listing them here is what
/// makes the removal consented rather than a silent side effect (issue #3644);
/// the message mirrors the after-the-fact "Removed … (deprecated; now using …)"
/// line, in the future tense.
///
/// Note: I/O errors are intentionally ignored - preview is best-effort
/// and shouldn't block the prompt flow.
pub fn show_install_preview(
    results: &[ConfigureResult],
    completion_results: &[CompletionResult],
    legacy_cleanups: &[(Shell, PathBuf)],
    cmd: &str,
) -> String {
    let bold = Style::new().bold();
    let mut blocks: Vec<String> = Vec::new();

    // Show shell extension changes
    for result in results {
        // Skip items that are already configured
        if matches!(result.action, ConfigAction::AlreadyExists) {
            continue;
        }

        let shell = result.shell;
        let path = format_path_for_display(&result.path);
        let what = shell_extension_label(shell);

        // Show the config content that will be added with gutter
        // Fish: show the wrapper (it's a complete file that sources the full function)
        // Other shells: show the one-liner that gets appended
        let content = if matches!(shell, Shell::Fish) {
            shell::ShellInit::with_prefix(shell, cmd.to_string())
                .generate_fish_wrapper()
                .unwrap_or_else(|_| result.config_line.clone())
        } else {
            result.config_line.clone()
        };
        let nushell_note = if matches!(shell, Shell::Nushell) {
            format!("\n{}", hint_message("Nushell support is experimental"))
        } else {
            String::new()
        };

        blocks.push(format!(
            "{} {} {what} for {bold}{shell}{bold:#} @ {bold}{path}{bold:#}\n{}{nushell_note}",
            result.action.symbol(),
            result.action.description(),
            format_bash_with_gutter(&content),
        ));
    }

    // Show completion changes (only fish has separate completion files)
    for result in completion_results {
        if matches!(result.action, ConfigAction::AlreadyExists) {
            continue;
        }

        let shell = result.shell;
        let path = format_path_for_display(&result.path);

        // Show the completion content that will be written
        let fish_completion = fish_completion_content(cmd);
        blocks.push(format!(
            "{} {} completions for {bold}{shell}{bold:#} @ {bold}{path}{bold:#}\n{}",
            result.action.symbol(),
            result.action.description(),
            format_bash_with_gutter(fish_completion.trim()),
        ));
    }

    // Show legacy files that will be removed. The canonical replacement is the
    // path this shell is being configured at (found in `results`), matching the
    // "now using <new>" the after-the-fact removal message shows.
    for (shell, legacy_path) in legacy_cleanups {
        let old_path = format_path_for_display(legacy_path);
        let new_path = results
            .iter()
            .find(|r| r.shell == *shell)
            .map(|r| format_path_for_display(&r.path))
            .unwrap_or_default();
        blocks.push(format!(
            "{INFO_SYMBOL} Will remove {bold}{old_path}{bold:#} (deprecated; now using {bold}{new_path}{bold:#})",
        ));
    }

    blocks.join("\n\n")
}

/// Format what will be uninstalled (shell extensions and completions), naming
/// the individual rc-file lines under each entry.
///
/// Returns the preview as a string (no trailing newline). The caller picks the
/// stream: `--dry-run` mutates nothing, so its preview is the command's answer
/// and goes to stdout; the same text inside the confirmation prompt is
/// narration and goes to stderr. See /writing-user-outputs.
pub fn show_uninstall_preview(
    results: &[UninstallResult],
    completion_results: &[UninstallResult],
) -> String {
    let bold = Style::new().bold();
    let mut lines: Vec<String> = Vec::new();

    for result in results {
        let shell = result.shell;
        let path = format_path_for_display(&result.path);

        // Deprecated files get a different message format
        if let Some(canonical) = &result.superseded_by {
            let canonical_path = format_path_for_display(canonical);
            lines.push(format!(
                "{INFO_SYMBOL} Will remove {bold}{path}{bold:#} (deprecated; now using {bold}{canonical_path}{bold:#})",
            ));
        } else {
            let what = shell_extension_label(shell);

            lines.push(format!(
                "{INFO_SYMBOL} Will remove {what} for {bold}{shell}{bold:#} @ {bold}{path}{bold:#}{}",
                format_matched_lines(&result.matched_lines),
            ));
        }
    }

    for result in completion_results {
        let shell = result.shell;
        let path = format_path_for_display(&result.path);

        lines.push(format!(
            "{INFO_SYMBOL} Will remove completions for {bold}{shell}{bold:#} @ {bold}{path}{bold:#}",
        ));
    }

    lines.join("\n")
}

/// The rc-file lines an uninstall entry covers, as a gutter block under the
/// entry's own line. Empty for a whole file worktrunk owns, whose path is
/// already the whole story.
pub(crate) fn format_matched_lines(matched_lines: &[String]) -> String {
    if matched_lines.is_empty() {
        return String::new();
    }
    format!("\n{}", format_bash_with_gutter(&matched_lines.join("\n")))
}

/// Prompt for install with [y/N/?] options
///
/// - `y` or `yes`: Accept and return true
/// - `n`, `no`, or empty: Decline and return false
/// - `?`: Show preview (via show_install_preview) and re-prompt
pub fn prompt_for_install(
    results: &[ConfigureResult],
    completion_results: &[CompletionResult],
    legacy_cleanups: &[(Shell, PathBuf)],
    cmd: &str,
    prompt_text: &str,
) -> Result<bool, String> {
    let response = prompt_yes_no_preview(prompt_text, || {
        // Mid-prompt re-preview is narration, so it goes to stderr (the trailing
        // blank separates it from the re-prompt). See /writing-user-outputs.
        eprintln!(
            "{}\n",
            show_install_preview(results, completion_results, legacy_cleanups, cmd)
        );
    })
    .map_err(|e| e.to_string())?;

    Ok(response == PromptResponse::Accepted)
}

/// Contents of fish's `completions/{cmd}.fish`.
pub(crate) fn fish_completion_content(cmd: &str) -> String {
    format!(
        "# worktrunk completions for fish\n{}\n",
        shell::fish_completion_line(cmd)
    )
}

/// Preview the shell completion files authorized by the install prompt.
///
/// Note: Bash and Zsh use inline lazy completions in the init script.
/// Fish uses a separate completion file at ~/.config/fish/completions/{cmd}.fish
/// that finds the command in PATH (with WORKTRUNK_BIN as optional override) to bypass the shell wrapper.
pub(crate) fn preview_shell_completions(
    configured: &[ConfigureResult],
    cmd: &str,
) -> Result<Vec<CompletionResult>, String> {
    let mut results = Vec::new();
    let fish_completion = fish_completion_content(cmd);

    for entry in configured {
        let shell = entry.shell;
        // Only fish has a separate completion file
        if shell != Shell::Fish {
            continue;
        }

        let completion_path = shell::fish_completion_path(cmd)
            .map_err(|e| format!("Failed to get completion path for {shell}: {e}"))?;

        let (action, preimage) = match fs::read(&completion_path) {
            Ok(existing) => {
                let action = if existing == fish_completion.as_bytes() {
                    ConfigAction::AlreadyExists
                } else {
                    ConfigAction::WouldAdd
                };
                (action, Some(existing))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                (ConfigAction::WouldCreate, None)
            }
            Err(error) => {
                return Err(format!(
                    "Failed to read {}: {error}",
                    format_path_for_display(&completion_path)
                ));
            }
        };

        results.push(CompletionResult {
            shell,
            path: completion_path,
            action,
            preimage,
        });
    }

    Ok(results)
}

/// Apply only completion writes authorized by the preview and still paired
/// with a shell extension in the apply-time scan.
fn apply_shell_completions(
    preview: Vec<CompletionResult>,
    configured: &[ConfigureResult],
    cmd: &str,
) -> Result<Vec<CompletionResult>, String> {
    let mut results = Vec::new();
    let fish_completion = fish_completion_content(cmd);

    for mut result in preview {
        if !configured.iter().any(|entry| entry.shell == result.shell) {
            continue;
        }
        if matches!(result.action, ConfigAction::AlreadyExists) {
            // No write was previewed, so concurrent changes win without validation.
            results.push(result);
            continue;
        }

        verify_completion_preimage(&result.path, result.preimage.as_deref())?;

        // Create parent directory if needed
        if let Some(parent) = result.path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Failed to create directory {}: {e}",
                    format_path_for_display(parent)
                )
            })?;
        }
        verify_completion_preimage(&result.path, result.preimage.as_deref())?;

        // Write the completion file
        write_atomically(&result.path, &fish_completion).map_err(|e| {
            format!(
                "Failed to write {}: {e}",
                format_path_for_display(&result.path)
            )
        })?;

        result.action = ConfigAction::Created;
        results.push(result);
    }

    Ok(results)
}

fn verify_completion_preimage(path: &Path, expected: Option<&[u8]>) -> Result<(), String> {
    verify_preimage(path, expected, "Shell completions")
}

/// Fail unless `path` still holds `expected` (`None`: still absent).
fn verify_preimage(path: &Path, expected: Option<&[u8]>, what: &str) -> Result<(), String> {
    let current = match fs::read(path) {
        Ok(content) => Some(content),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(format!(
                "Failed to verify {} @ {}: {error}",
                what.to_lowercase(),
                format_path_for_display(path)
            ));
        }
    };
    if current.as_deref() == expected {
        Ok(())
    } else {
        Err(format!(
            "{what} changed after preview @ {}; run the command again",
            format_path_for_display(path)
        ))
    }
}

pub fn handle_unconfigure_shell(
    shell_filter: Option<Shell>,
    skip_confirmation: bool,
    dry_run: bool,
) -> Result<UninstallScanResult, String> {
    let preview = scan_for_uninstall(shell_filter)?;

    // If nothing to do, return early
    if preview.results.is_empty() && preview.completion_results.is_empty() {
        return Ok(preview);
    }

    // For --dry-run, show preview and return without prompting or applying. The
    // early-return above guarantees at least one result, and
    // show_uninstall_preview emits a line per result, so the preview is never
    // empty here (unlike the install path, where AlreadyExists entries are
    // skipped and the preview can be empty). The preview is the command's
    // answer, so it goes to stdout. See /writing-user-outputs.
    if dry_run {
        println!(
            "{}",
            show_uninstall_preview(&preview.results, &preview.completion_results)
        );
        return Ok(preview);
    }

    // Show what will be done and ask for confirmation (unless --yes flag is used)
    if !skip_confirmation
        && !prompt_for_uninstall_confirmation(&preview.results, &preview.completion_results)?
    {
        return Err("Cancelled by user".to_string());
    }

    // User confirmed (or --yes flag was used), so apply exactly the paths and
    // rc-line multiplicities represented by the preview above.
    preview.apply()
}

/// Uninstall scans the shell-owned directories and removes every worktrunk-managed
/// file or line, regardless of the binary name it was installed under.
///
/// For Fish/Nushell wrapper files and Fish completion files (one file per binary
/// name), this lists the owning directories and admits any file whose content
/// matches the worktrunk marker (`is_worktrunk_managed_content`, or the
/// completion header for `completions/`). For Bash/Zsh/PowerShell (line-based),
/// it scans the rc/profile files and uses `is_shell_integration_line_for_uninstall`.
/// No `--cmd` is needed because the marker is the content, not the file name.
fn scan_for_uninstall(shell_filter: Option<Shell>) -> Result<UninstallScanResult, String> {
    // For uninstall, scan every shell (Shell::all includes PowerShell) to clean
    // up any existing profiles.
    let default_shells = Shell::all();

    let shells = shell_filter.map_or(default_shells, |shell| vec![shell]);

    let home =
        shell::home_dir_required().map_err(|e| format!("Cannot determine home directory: {e}"))?;

    let mut results = Vec::new();
    let mut skipped_manual = Vec::new();
    let mut not_found = Vec::new();

    for &shell in &shells {
        match shell {
            Shell::Fish => {
                // Uninstall follows fish's own config dir, so it scans the
                // directory install writes to. A wrapper an older worktrunk
                // left under `~/.config/fish` while `$XDG_CONFIG_HOME` pointed
                // elsewhere is not chased: fish never loaded it, so it is not
                // integration to remove.
                let functions_dir = shell::fish_config_dir(&home).join("functions");
                let confd_dir = home.join(".config").join("fish").join("conf.d");

                let canonical =
                    scan_managed_files(&functions_dir, "fish", is_worktrunk_managed_content)?;
                let legacy = scan_managed_files(&confd_dir, "fish", is_worktrunk_managed_content)?;
                let found_any = !canonical.is_empty() || !legacy.is_empty();

                for (path, content) in &canonical {
                    results.push(UninstallResult {
                        shell,
                        path: path.clone(),
                        superseded_by: None,
                        matched_lines: Vec::new(),
                        preimage: UninstallPreimage::WholeFile(content.clone()),
                    });
                }

                for (path, content) in &legacy {
                    let superseded_by = path.file_name().map(|n| functions_dir.join(n));
                    results.push(UninstallResult {
                        shell,
                        path: path.clone(),
                        superseded_by,
                        matched_lines: Vec::new(),
                        preimage: UninstallPreimage::WholeFile(content.clone()),
                    });
                }

                if !found_any {
                    not_found.push((shell, functions_dir));
                }
            }

            Shell::Nushell => {
                let mut found_any = false;
                let candidates = shell::nushell_autoload_candidates(&home);
                for autoload_dir in &candidates {
                    let nu_files =
                        scan_managed_files(autoload_dir, "nu", is_worktrunk_managed_content)?;
                    for (path, content) in &nu_files {
                        found_any = true;
                        results.push(UninstallResult {
                            shell,
                            path: path.clone(),
                            superseded_by: None,
                            matched_lines: Vec::new(),
                            preimage: UninstallPreimage::WholeFile(content.clone()),
                        });
                    }
                }
                if !found_any {
                    // Report the first candidate's autoload dir as the expected location
                    if let Some(first) = candidates.first() {
                        not_found.push((shell, first.clone()));
                    }
                }
            }

            Shell::Bash | Shell::Zsh | Shell::PowerShell => {
                let paths = shell::line_based_config_paths(shell, &home);
                let mut found = false;

                for path in &paths {
                    if !path.exists() {
                        continue;
                    }

                    let (uninstall, manual_lines) = scan_rc_file_for_uninstall(shell, path)?;
                    if let Some(result) = uninstall {
                        results.push(result);
                        found = true;
                    }
                    if !manual_lines.is_empty() {
                        skipped_manual.push((shell, path.clone(), manual_lines));
                        found = true;
                    }
                }

                if !found && let Some(first_path) = paths.first() {
                    not_found.push((shell, first_path.clone()));
                }
            }
        }
    }

    // Fish completion files carry their own header marker, so they are scanned
    // the same way as the wrappers — a completion whose wrapper is already gone
    // is still cleaned up.
    let mut completion_results = Vec::new();
    let mut completion_not_found = Vec::new();
    if shells.contains(&Shell::Fish) {
        let completions_dir = shell::fish_config_dir(&home).join("completions");
        let completions =
            scan_managed_files(&completions_dir, "fish", is_worktrunk_completion_content)?;
        if completions.is_empty() {
            completion_not_found.push((Shell::Fish, completions_dir));
        }
        for (path, content) in completions {
            completion_results.push(UninstallResult {
                shell: Shell::Fish,
                path,
                superseded_by: None,
                matched_lines: Vec::new(),
                preimage: UninstallPreimage::WholeFile(content),
            });
        }
    }

    Ok(UninstallScanResult {
        results,
        completion_results,
        skipped_manual,
        not_found,
        completion_not_found,
    })
}

/// List `*.{extension}` files in `dir` whose content `is_managed` accepts.
/// Returns empty if `dir` does not exist; sorted so removal order is stable.
fn scan_managed_files(
    dir: &Path,
    extension: &str,
    is_managed: fn(&str) -> bool,
) -> Result<Vec<(PathBuf, Vec<u8>)>, String> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("Failed to read {}: {e}", format_path_for_display(dir)))?;
    let mut out = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|e| format!("Failed to read {}: {e}", format_path_for_display(dir)))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some(extension) {
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let content = match fs::read(&path) {
            Ok(content) => content,
            Err(_) => continue, // unreadable file: skip, don't fail the whole uninstall
        };
        if std::str::from_utf8(&content).is_ok_and(is_managed) {
            out.push((path, content));
        }
    }
    out.sort_by(|(left, _), (right, _)| left.cmp(right));
    Ok(out)
}

fn scan_rc_file_for_uninstall(
    shell: Shell,
    path: &Path,
) -> Result<(Option<UninstallResult>, Vec<String>), String> {
    let content = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {}", format_path_for_display(path), e))?;

    let mut raw_lines = Vec::new();
    let mut manual_lines = Vec::new();
    for line in content.lines() {
        if shell::is_shell_integration_line_for_uninstall(line, shell) {
            raw_lines.push(line.to_string());
        } else if shell::is_recognized_shell_integration_line(line) {
            manual_lines.push(line.trim().to_string());
        }
    }

    let uninstall = (!raw_lines.is_empty()).then(|| UninstallResult {
        shell,
        path: path.to_path_buf(),
        superseded_by: None,
        matched_lines: raw_lines.clone(),
        preimage: UninstallPreimage::RcLines(raw_lines),
    });

    Ok((uninstall, manual_lines))
}

fn uninstall_previewed_lines(
    path: &Path,
    previewed_lines: &[String],
) -> Result<Vec<String>, String> {
    let content = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {}", format_path_for_display(path), e))?;
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    let mut remaining = previewed_lines.to_vec();
    let mut removed = Vec::new();

    // Remove matching lines and any immediately preceding blank line
    // (install adds "\n{line}\n", so we remove both the blank and the integration line)
    let mut indices_to_remove = HashSet::new();
    for (index, line) in lines.iter().enumerate() {
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some(position) = remaining.iter().position(|candidate| candidate == line) {
            removed.push(remaining.remove(position).trim().to_string());
            indices_to_remove.insert(index);
            if index > 0 && lines[index - 1].trim().is_empty() {
                indices_to_remove.insert(index - 1);
            }
        }
    }
    if indices_to_remove.is_empty() {
        return Ok(removed);
    }
    let new_content: String = lines
        .iter()
        .enumerate()
        .filter(|(i, _)| !indices_to_remove.contains(i))
        .map(|(_, line)| *line)
        .collect();

    write_atomically(path, &new_content)
        .map_err(|e| format!("Failed to write {}: {e}", format_path_for_display(path)))?;
    Ok(removed)
}

/// Show what uninstall would take, then ask.
///
/// Renders through `show_uninstall_preview` so the confirmation lists the exact
/// rc-file lines `--dry-run` lists — the user approves the lines, not just the
/// file. Shown inside the prompt, so it narrates to stderr rather than joining
/// the `--dry-run` answer on stdout. See /writing-user-outputs.
fn prompt_for_uninstall_confirmation(
    results: &[UninstallResult],
    completion_results: &[UninstallResult],
) -> Result<bool, String> {
    eprintln!("{}", show_uninstall_preview(results, completion_results));

    // Separate the prompt from the preview above; the prompt emits no leading
    // blank of its own.
    eprintln!();
    crate::output::prompt::prompt_yes_no("Proceed?").map_err(|e| e.to_string())
}

/// Show samples of all output message types
pub fn handle_show_theme() {
    use color_print::cformat;
    use worktrunk::styling::{
        error_message, hint_message, info_message, progress_message, success_message,
    };

    // Progress
    eprintln!(
        "{}",
        progress_message(cformat!("Rebasing <bold>feature</> onto <bold>main</>..."))
    );

    // Success
    eprintln!(
        "{}",
        success_message(cformat!(
            "Created worktree for <bold>feature</> @ <bold>/path/to/worktree</>"
        ))
    );

    // Error
    eprintln!(
        "{}",
        error_message(cformat!("Branch <bold>feature</> not found"))
    );

    // Warning
    eprintln!(
        "{}",
        warning_message(cformat!("Branch <bold>feature</> has uncommitted changes"))
    );

    // Hint
    eprintln!(
        "{}",
        hint_message(cformat!("To rebase onto main, run <underline>wt merge</>"))
    );

    // Info
    eprintln!("{}", info_message(cformat!("Showing <bold>5</> worktrees")));

    eprintln!();

    // Gutter - error details (plain text, no syntax highlighting)
    eprintln!("{}", info_message("Gutter formatting (error details):"));
    eprintln!(
        "{}",
        format_with_gutter("expected `=`, found newline at line 3 column 1", None,)
    );

    eprintln!();

    // Gutter - TOML config (syntax highlighted)
    eprintln!("{}", info_message("Gutter formatting (config):"));
    eprintln!(
        "{}",
        format_toml("[commit.generation]\ncommand = \"llm --model claude\"")
    );

    eprintln!();

    // Gutter - bash code (short, long wrapping, multi-line string, multi-line command, and template)
    eprintln!("{}", info_message("Gutter formatting (shell code):"));
    eprintln!(
        "{}",
        format_bash_with_gutter(
            "eval \"$(wt config shell init bash)\"\necho 'This is a long command that will wrap to the next line when the terminal is narrow enough to require wrapping.'\necho 'hello\nworld'\ncargo build --release &&\ncargo test\ncp {{ repo_path }}/target {{ worktree_path }}/target"
        )
    );

    eprintln!();

    // Prompt
    eprintln!("{}", info_message("Prompt formatting:"));
    eprintln!("{} ", prompt_message("Proceed? [y/N]"));

    eprintln!();

    // Color palette — each color rendered in itself
    eprintln!("{}", info_message("Color palette:"));
    use anstyle::{AnsiColor, Color};
    let fg = |c: AnsiColor| Some(Color::Ansi(c));
    let palette: &[(&str, Style)] = &[
        ("red", Style::new().fg_color(fg(AnsiColor::Red))),
        ("green", Style::new().fg_color(fg(AnsiColor::Green))),
        ("yellow", Style::new().fg_color(fg(AnsiColor::Yellow))),
        ("blue", Style::new().fg_color(fg(AnsiColor::Blue))),
        ("cyan", Style::new().fg_color(fg(AnsiColor::Cyan))),
        ("bold", Style::new().bold()),
        ("dim", Style::new().dimmed()),
        ("bold red", Style::new().fg_color(fg(AnsiColor::Red)).bold()),
        (
            "bold green",
            Style::new().fg_color(fg(AnsiColor::Green)).bold(),
        ),
        (
            "bold yellow",
            Style::new().fg_color(fg(AnsiColor::Yellow)).bold(),
        ),
        (
            "bold cyan",
            Style::new().fg_color(fg(AnsiColor::Cyan)).bold(),
        ),
        (
            "dim bright-black",
            Style::new().fg_color(fg(AnsiColor::BrightBlack)).dimmed(),
        ),
        (
            "dim blue",
            Style::new().fg_color(fg(AnsiColor::Blue)).dimmed(),
        ),
        (
            "dim green",
            Style::new().fg_color(fg(AnsiColor::Green)).dimmed(),
        ),
        (
            "dim cyan",
            Style::new().fg_color(fg(AnsiColor::Cyan)).dimmed(),
        ),
        (
            "dim magenta",
            Style::new().fg_color(fg(AnsiColor::Magenta)).dimmed(),
        ),
        (
            "dim yellow",
            Style::new().fg_color(fg(AnsiColor::Yellow)).dimmed(),
        ),
    ];

    let palette_text: String = palette
        .iter()
        .map(|(name, style)| format!("{style}{name}{style:#}"))
        .collect::<Vec<_>>()
        .join("\n");
    eprintln!("{}", format_with_gutter(&palette_text, None));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_action_description() {
        assert_eq!(ConfigAction::Added.description(), "Added");
        assert_eq!(
            ConfigAction::AlreadyExists.description(),
            "Already configured"
        );
        assert_eq!(ConfigAction::Created.description(), "Created");
        assert_eq!(ConfigAction::WouldAdd.description(), "Will add");
        assert_eq!(ConfigAction::WouldCreate.description(), "Will create");
    }

    #[test]
    fn test_config_action_emoji() {
        assert_eq!(ConfigAction::Added.symbol(), SUCCESS_SYMBOL);
        assert_eq!(ConfigAction::Created.symbol(), SUCCESS_SYMBOL);
        assert_eq!(ConfigAction::AlreadyExists.symbol(), INFO_SYMBOL);
        assert_eq!(ConfigAction::WouldAdd.symbol(), INFO_SYMBOL);
        assert_eq!(ConfigAction::WouldCreate.symbol(), INFO_SYMBOL);
    }

    #[test]
    fn test_fish_completion_content() {
        insta::assert_snapshot!(fish_completion_content("wt"));
    }

    #[test]
    fn test_fish_completion_content_custom_cmd() {
        insta::assert_snapshot!(fish_completion_content("myapp"));
    }

    /// The `worktrunk-bin` AUR package installs fish completions from a
    /// heredoc in `.github/aur/PKGBUILD` — makepkg runs no Rust, so that
    /// literal is a hand-copied second copy of `fish_completion_content("wt")`,
    /// as its own `TODO` says. Nothing else pins the two together: editing the
    /// generator here ships a stale completion to AUR users on the next
    /// release, and the only symptom is someone's tab-completion quietly
    /// producing nothing. `release.yaml` still publishes the package: the docs
    /// point at the official Arch package now, but `worktrunk-bin` was kept
    /// publishing deliberately (#2052) and users track it for newer releases.
    ///
    /// `.github/aur/PKGBUILD` is read at test time and so never appears in
    /// coverage; the `workspace.metadata.affected.rule` for it in `Cargo.toml`
    /// is what force-selects this test when the PKGBUILD alone changes.
    #[test]
    fn test_aur_pkgbuild_ships_the_current_fish_completion() {
        let pkgbuild_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/aur/PKGBUILD");
        let pkgbuild = std::fs::read_to_string(&pkgbuild_path)
            .unwrap_or_else(|err| panic!("read {}: {err}", pkgbuild_path.display()));
        let expected = fish_completion_content("wt");
        assert!(
            pkgbuild.contains(&expected),
            ".github/aur/PKGBUILD ships a fish completion that no longer matches \
             `fish_completion_content(\"wt\")`. Replace the body of its heredoc with:\n\n{expected}"
        );
    }

    #[test]
    fn test_verify_completion_preimage_rejects_changed_state() {
        let previewed = b"# previewed completion\n".as_slice();
        for (name, expected, current) in [
            ("created", None, Some(b"# user completion\r\n".as_slice())),
            ("replaced", Some(previewed), Some(b"user\r\n".as_slice())),
            ("deleted", Some(previewed), None),
        ] {
            let dir = worktrunk::testing::tempdir().unwrap();
            let completion = dir.path().join("wt.fish");
            if let Some(content) = current {
                fs::write(&completion, content).unwrap();
            }

            let error = verify_completion_preimage(&completion, expected).unwrap_err();
            assert!(error.contains("changed after preview"), "{name}: {error}");
            assert_eq!(fs::read(&completion).ok().as_deref(), current, "{name}");
        }
    }

    #[test]
    fn test_apply_shell_completions_verifies_before_creating_parent() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let completion = dir.path().join("removed/wt.fish");
        let preview = CompletionResult {
            shell: Shell::Fish,
            path: completion.clone(),
            action: ConfigAction::WouldAdd,
            preimage: Some(b"# previewed completion\n".to_vec()),
        };
        let configured = ConfigureResult {
            shell: Shell::Fish,
            path: dir.path().join("functions/wt.fish"),
            action: ConfigAction::Created,
            config_line: String::new(),
            wrapper_preimage: None,
        };

        let result = apply_shell_completions(vec![preview], &[configured], "wt");

        assert!(result.is_err(), "missing preimage should be rejected");
        assert!(!completion.parent().unwrap().exists());
    }

    /// Preview a wrapper, run `change` while the "prompt" waits, then apply.
    fn apply_wrapper_after(
        initial: Option<&str>,
        change: impl FnOnce(&Path),
    ) -> (
        PathBuf,
        Result<Option<ConfigureResult>, String>,
        tempfile::TempDir,
    ) {
        let dir = worktrunk::testing::tempdir().unwrap();
        let path = dir.path().join("wt.fish");
        if let Some(initial) = initial {
            fs::write(&path, initial).unwrap();
        }
        let wrapper = "function wt\nend";
        let preview = configure_wrapper_file(Shell::Fish, &path, wrapper, true, true, "", None)
            .unwrap()
            .unwrap();
        change(&path);
        let applied =
            configure_wrapper_file(Shell::Fish, &path, wrapper, false, true, "", Some(&preview));
        (path, applied, dir)
    }

    #[test]
    fn test_wrapper_apply_keeps_file_created_during_prompt() {
        let (path, applied, _dir) =
            apply_wrapper_after(None, |path| fs::write(path, "# mine\n").unwrap());
        let error = applied.err().expect("created wrapper should be rejected");
        assert!(error.contains("changed after preview"), "{error}");
        assert_eq!(fs::read_to_string(path).unwrap(), "# mine\n");
    }

    #[test]
    fn test_wrapper_apply_keeps_file_edited_during_prompt() {
        let (path, applied, _dir) = apply_wrapper_after(Some("# old wrapper\n"), |path| {
            fs::write(path, "# edited\n").unwrap()
        });
        let error = applied.err().expect("edited wrapper should be rejected");
        assert!(error.contains("changed after preview"), "{error}");
        assert_eq!(fs::read_to_string(path).unwrap(), "# edited\n");
    }

    #[test]
    fn test_wrapper_apply_leaves_installed_wrapper_edited_during_prompt() {
        let (path, applied, _dir) = apply_wrapper_after(Some("function wt\nend\n"), |path| {
            fs::write(path, "# edited\n").unwrap()
        });
        let applied = applied.unwrap().unwrap();
        assert_eq!(applied.action, ConfigAction::AlreadyExists);
        assert_eq!(fs::read_to_string(path).unwrap(), "# edited\n");
    }

    #[test]
    fn test_wrapper_apply_writes_unchanged_preview() {
        for initial in [None, Some("# old wrapper\n")] {
            let (path, applied, _dir) = apply_wrapper_after(initial, |_| {});
            assert_eq!(applied.unwrap().unwrap().action, ConfigAction::Created);
            assert_eq!(fs::read_to_string(path).unwrap(), "function wt\nend\n");
        }
    }

    #[test]
    fn test_wrapper_write_error_messages() {
        let path = Path::new("/home/user/.config/fish/functions/wt.fish");
        let display = format_path_for_display(path);
        assert_eq!(
            format_wrapper_write_error(path, &io::Error::from(io::ErrorKind::AlreadyExists)),
            format!("Shell integration changed after preview @ {display}; run the command again")
        );
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        assert_eq!(
            format_wrapper_write_error(path, &denied),
            format!("Failed to write {display}: {denied}")
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_wrapper_apply_keeps_dangling_symlink() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let path = dir.path().join("wt.fish");
        std::os::unix::fs::symlink(dir.path().join("missing"), &path).unwrap();
        let wrapper = "function wt\nend";
        let preview = configure_wrapper_file(Shell::Fish, &path, wrapper, true, true, "", None)
            .unwrap()
            .unwrap();
        assert_eq!(preview.action, ConfigAction::WouldCreate);

        let error =
            configure_wrapper_file(Shell::Fish, &path, wrapper, false, true, "", Some(&preview))
                .err()
                .expect("dangling symlink should be rejected");
        assert!(error.contains("dangling symlink"), "{error}");
        assert!(path.is_symlink());
    }

    #[test]
    fn test_wrapper_skipped_without_autoload_directory() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let path = dir.path().join("functions/wt.fish");
        let result = configure_wrapper_file(
            Shell::Fish,
            &path,
            "function wt\nend",
            true,
            false,
            "",
            None,
        );
        assert!(result.unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn test_wrapper_replace_reports_write_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = worktrunk::testing::tempdir().unwrap();
        let path = dir.path().join("wt.fish");
        fs::write(&path, "# old wrapper\n").unwrap();
        if !make_directory_unwritable(dir.path()) {
            return;
        }
        let result = configure_wrapper_file(
            Shell::Fish,
            &path,
            "function wt\nend",
            false,
            true,
            "",
            None,
        );
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let error = result
            .err()
            .expect("read-only directory should reject the write");
        assert!(error.starts_with("Failed to write"), "{error}");
        assert_eq!(fs::read_to_string(path).unwrap(), "# old wrapper\n");
    }

    #[test]
    fn test_apply_shell_completions_skips_shell_missing_from_apply_scan() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let completion = dir.path().join("wt.fish");
        let preview = CompletionResult {
            shell: Shell::Fish,
            path: completion.clone(),
            action: ConfigAction::WouldCreate,
            preimage: None,
        };

        apply_shell_completions(vec![preview], &[], "wt").unwrap();

        assert!(!completion.exists());
    }

    // Note: should_auto_configure_powershell() is tested via WORKTRUNK_TEST_POWERSHELL_ENV
    // override in tests/integration_tests/configure_shell.rs.

    #[test]
    fn test_fish_code_lines_strips_comments_and_blanks() {
        let source = "# comment\n\nfunction wt\n    command wt $argv\nend\n";
        assert_eq!(
            fish_code_lines(source),
            vec!["function wt", "command wt $argv", "end"]
        );
    }

    #[test]
    fn test_fish_code_lines_matches_despite_different_comments() {
        let old = "# Docs: https://worktrunk.dev/docs/shell-integration\nfunction wt\n    command wt $argv\nend";
        let new = "# Docs: https://worktrunk.dev/config/#shell-integration\nfunction wt\n    command wt $argv\nend";
        assert_eq!(fish_code_lines(old), fish_code_lines(new));
    }

    #[test]
    fn test_completion_content_matches_only_a_file_opening_with_the_header() {
        assert!(is_worktrunk_completion_content(&fish_completion_content(
            "git-wt"
        )));
        assert!(!is_worktrunk_completion_content(
            "# my completions, after # worktrunk completions for fish\ncomplete -c foo\n"
        ));
    }

    #[test]
    fn test_managed_content_matches_wrappers_not_mentions() {
        // Ours: the header every wrapper template carries, under any binary
        // name, plus the headerless legacy `conf.d/{cmd}.fish`, whose code
        // lines are nothing but the installer-generated fish init line.
        for content in [
            "# worktrunk shell integration for fish\nfunction git-wt\nend\n",
            "# worktrunk shell integration for nushell\ndef --env wt [] {}\n",
            "# added by worktrunk\nif type -q wt; command wt config shell init fish | source; end\n",
            "if type -q git-wt; command git-wt config shell init fish --cmd=git-wt | source; end\n",
        ] {
            assert!(is_worktrunk_managed_content(content), "{content}");
        }

        // Not ours: the uninstall scan walks directories the user owns and has
        // only the contents to go on, so a file that merely mentions the command
        // must survive — as must a user's own file that runs the init line amid
        // other code, or a hand-written manual init line `install` never wrote.
        for content in [
            "wt config shell init fish | source",
            "function notes\n    echo run wt config shell init fish to set up\nend\n",
            "# reminder: wt config shell init fish\nfunction helpers\n    cat ~/.aliases | source\nend\n",
            "function helper\n    command wt config shell init fish | source\nend\n",
            // The header only marks a file worktrunk wrote where the file opens
            // with it; a user's file that quotes it further down is theirs.
            "function my_wt\n    # adapted from: # worktrunk shell integration for fish\n    command wt $argv\nend\n",
            "",
        ] {
            assert!(!is_worktrunk_managed_content(content), "{content}");
        }
    }

    #[test]
    fn test_line_based_config_paths_fish_and_nushell_have_no_line_files() {
        // Fish and Nushell are configured via wrapper files, not line-based rc
        // edits, so the line-based path list is empty for them.
        let home = Path::new("/home/user");
        assert!(shell::line_based_config_paths(Shell::Fish, home).is_empty());
        assert!(shell::line_based_config_paths(Shell::Nushell, home).is_empty());
    }

    #[test]
    fn test_scan_managed_files_skips_wrong_extension_and_directories() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let root = dir.path();
        // Wrong extension: skipped.
        fs::write(root.join("notes.txt"), "anything").unwrap();
        // A directory carrying the wrapper extension: skipped (not a file).
        fs::create_dir(root.join("nested.fish")).unwrap();
        assert!(
            scan_managed_files(root, "fish", is_worktrunk_managed_content)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_remove_config_file_requires_matching_preimage() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let wrapper = dir.path().join("wt.fish");
        let previewed = b"# worktrunk shell integration for fish\n";
        fs::write(&wrapper, "# user replacement\n").unwrap();

        let error = remove_config_file(&wrapper, previewed).unwrap_err();

        assert!(error.contains("changed after preview"), "{error}");
        assert_eq!(fs::read(&wrapper).unwrap(), b"# user replacement\n");

        fs::write(&wrapper, previewed).unwrap();
        assert!(remove_config_file(&wrapper, previewed).unwrap());
        assert!(!wrapper.exists());
        assert!(!remove_config_file(&wrapper, previewed).unwrap());
    }

    #[test]
    fn test_preimage_verification_rejects_directories() {
        let dir = worktrunk::testing::tempdir().unwrap();

        let integration_error = remove_config_file(dir.path(), b"").unwrap_err();
        let completion_error = verify_completion_preimage(dir.path(), None).unwrap_err();

        assert!(
            integration_error.contains("Failed to verify shell integration"),
            "{integration_error}"
        );
        assert!(
            completion_error.contains("Failed to verify shell completions"),
            "{completion_error}"
        );
    }

    #[test]
    fn test_configure_shell_rejects_invalid_utf8_before_modifying_file() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let rc = dir.path().join(".zshrc");
        let content = b"# non-UTF-8: \xff\n";
        fs::write(&rc, content).unwrap();

        let error = configure_shell_file(Shell::Zsh, &rc, false, false, "wt", None)
            .err()
            .expect("invalid UTF-8 should be rejected");

        assert!(error.contains("Failed to read line"), "{error}");
        assert_eq!(fs::read(rc).unwrap(), content);
    }

    #[test]
    fn test_configure_shell_already_exists_before_invalid_utf8() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let rc = dir.path().join(".zshrc");
        let content = b"eval \"$(wt config shell init zsh)\"\n# non-UTF-8: \xff\n";
        fs::write(&rc, content).unwrap();

        let result = configure_shell_file(Shell::Zsh, &rc, false, false, "wt", None).unwrap();

        assert_eq!(result.unwrap().action, ConfigAction::AlreadyExists);
        assert_eq!(fs::read(&rc).unwrap(), content);
    }

    #[cfg(unix)]
    #[test]
    fn test_configure_shell_reports_dangling_symlink() {
        use std::os::unix::fs::symlink;

        let dir = worktrunk::testing::tempdir().unwrap();
        let rc = dir.path().join(".zshrc");
        let target = dir.path().join("missing-target");
        symlink(&target, &rc).unwrap();

        let error = configure_shell_file(Shell::Zsh, &rc, false, true, "wt", None)
            .err()
            .expect("dangling symlink should be rejected");

        assert_eq!(
            error,
            format!(
                "Failed to create {}: path is a dangling symlink; restore its target or remove the link, then rerun",
                format_path_for_display(&rc)
            )
        );
        assert_eq!(fs::read_link(&rc).unwrap(), target);
    }

    #[cfg(unix)]
    #[test]
    fn test_configure_shell_reports_non_symlink_create_error() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let rc = dir.path().join("x".repeat(300));

        let error = configure_shell_file(Shell::Zsh, &rc, false, true, "wt", None)
            .err()
            .expect("overlong filename should be rejected");

        assert!(
            error.starts_with(&format!(
                "Failed to write to {}:",
                format_path_for_display(&rc)
            )),
            "{error}"
        );
        assert!(!error.contains("dangling symlink"), "{error}");
    }

    #[test]
    fn test_new_rc_error_reports_concurrent_creator() {
        let path = Path::new("/home/user/.zshrc");
        let error = io::Error::from(io::ErrorKind::AlreadyExists);

        assert_eq!(
            format_new_rc_error(path, &error),
            format!(
                "Failed to create {}: another process created it first; rerun to append",
                format_path_for_display(path)
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_new_rc_error_reports_live_symlink_as_concurrent_creator() {
        use std::os::unix::fs::symlink;

        let dir = worktrunk::testing::tempdir().unwrap();
        let target = dir.path().join("target");
        let path = dir.path().join(".zshrc");
        fs::write(&target, "# concurrent config\n").unwrap();
        symlink(target, &path).unwrap();
        let error = io::Error::from(io::ErrorKind::AlreadyExists);

        assert_eq!(
            format_new_rc_error(&path, &error),
            format!(
                "Failed to create {}: another process created it first; rerun to append",
                format_path_for_display(&path)
            )
        );
    }

    #[test]
    fn test_configure_shell_appends_without_replacing_existing_file() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let rc = dir.path().join(".zshrc");
        let hard_link = dir.path().join("zshrc-hard-link");
        fs::write(&rc, "export EDITOR=hx\n").unwrap();
        fs::hard_link(&rc, &hard_link).unwrap();

        let result = configure_shell_file(Shell::Zsh, &rc, false, false, "wt", None).unwrap();

        assert_eq!(result.unwrap().action, ConfigAction::Added);
        let expected = concat!(
            "export EDITOR=hx\n",
            "\n",
            "if command -v wt >/dev/null 2>&1; then eval \"$(command wt config shell init zsh)\"; fi\n"
        );
        assert_eq!(fs::read_to_string(&rc).unwrap(), expected);
        assert_eq!(fs::read_to_string(&hard_link).unwrap(), expected);
    }

    #[test]
    fn test_configure_shell_opens_rc_with_exclusive_lock() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let rc = dir.path().join(".zshrc");
        fs::write(&rc, "export EDITOR=hx\n").unwrap();

        let locked = open_locked_rc_file(&rc).unwrap();
        let contender = fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&rc)
            .unwrap();
        assert!(contender.try_lock_exclusive().is_err());
        drop(locked);
        // A child that a concurrent test forks while `locked` is open inherits
        // the lock until it execs, so the release can take an instant to land.
        worktrunk::testing::wait_for("the rc lock to be released", || {
            contender.try_lock_exclusive().is_ok()
        });
    }

    #[test]
    fn test_open_locked_rc_file_reports_open_errors() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let missing = dir.path().join("missing-zshrc");

        let error = open_locked_rc_file(&missing).unwrap_err();

        assert!(error.starts_with(&format!(
            "Failed to open {} for writing:",
            format_path_for_display(&missing)
        )));
    }

    #[test]
    fn test_append_shell_integration_reports_write_errors() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let rc = dir.path().join(".zshrc");
        let original = "export EDITOR=hx\n";
        fs::write(&rc, original).unwrap();
        let mut read_only = fs::File::open(&rc).unwrap();
        let config_line = Shell::Zsh.config_line("wt");

        let error = append_shell_integration_if_missing(
            &mut read_only,
            &rc,
            Shell::Zsh,
            "wt",
            &config_line,
        )
        .unwrap_err();

        assert!(error.starts_with(&format!(
            "Failed to write to {}:",
            format_path_for_display(&rc)
        )));
        assert_eq!(fs::read_to_string(&rc).unwrap(), original);
    }

    #[test]
    fn test_configure_shell_rereads_open_file_before_appending() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let rc = dir.path().join(".zshrc");
        fs::write(&rc, "export EDITOR=hx\n").unwrap();

        let mut pending_installer = fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&rc)
            .unwrap();

        let config_line = Shell::Zsh.config_line("wt");
        let mut concurrent_installer = fs::OpenOptions::new().append(true).open(&rc).unwrap();
        write!(concurrent_installer, "\n{config_line}\n").unwrap();
        drop(concurrent_installer);

        let action = append_shell_integration_if_missing(
            &mut pending_installer,
            &rc,
            Shell::Zsh,
            "wt",
            &config_line,
        )
        .unwrap();

        assert_eq!(action, ConfigAction::AlreadyExists);
        assert_eq!(
            fs::read_to_string(&rc)
                .unwrap()
                .matches(&config_line)
                .count(),
            1
        );
    }

    #[test]
    fn test_uninstall_previewed_lines_preserves_mixed_line_endings() {
        let dir = worktrunk::testing::tempdir().unwrap();
        let rc = dir.path().join("profile.ps1");
        let integration = "Invoke-Expression (& wt config shell init powershell)";
        fs::write(
            &rc,
            format!(
                "$env:EDITOR = 'hx'\r\n{integration}\nSet-Alias ll Get-ChildItem\r\n$env:PAGER = 'less'\n"
            ),
        )
        .unwrap();

        let removed =
            uninstall_previewed_lines(&rc, &[integration.to_owned(), integration.to_owned()])
                .unwrap();

        assert_eq!(removed, [integration]);
        assert_eq!(
            fs::read(&rc).unwrap(),
            b"$env:EDITOR = 'hx'\r\nSet-Alias ll Get-ChildItem\r\n$env:PAGER = 'less'\n"
        );
    }

    /// An rc file with one integration line and content the user owns on either
    /// side of it. Unix-only, like the atomic-rewrite tests that use it: mode
    /// and symlink semantics have no Windows equivalent.
    #[cfg(unix)]
    const RC_INTEGRATION: &str = "eval \"$(wt config shell init bash)\"";
    #[cfg(unix)]
    const RC_AFTER_UNINSTALL: &str = "export EDITOR=hx\nalias ll='ls -l'\n";

    #[cfg(unix)]
    fn write_rc(path: &Path) {
        fs::write(
            path,
            format!("export EDITOR=hx\n\n{RC_INTEGRATION}\nalias ll='ls -l'\n"),
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn uninstall_rc(path: &Path) -> Result<(), String> {
        uninstall_previewed_lines(path, &[RC_INTEGRATION.to_owned()]).map(|_| ())
    }

    #[cfg(unix)]
    fn make_directory_unwritable(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(path, fs::Permissions::from_mode(0o500)).unwrap();
        let probe = path.join("__probe");
        if fs::write(&probe, "").is_err() {
            true
        } else {
            fs::remove_file(probe).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            std::eprintln!("Skipping - running with elevated privileges");
            false
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_uninstall_from_file_preserves_mode_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = worktrunk::testing::tempdir().unwrap();
        let rc = dir.path().join(".bashrc");
        write_rc(&rc);
        // 0644 is the usual rc mode and differs from the 0600 a fresh temp file
        // is created with, so an uncopied mode shows up as a diff.
        fs::set_permissions(&rc, fs::Permissions::from_mode(0o644)).unwrap();

        uninstall_rc(&rc).unwrap();

        assert_eq!(fs::read_to_string(&rc).unwrap(), RC_AFTER_UNINSTALL);
        assert_eq!(
            fs::metadata(&rc).unwrap().permissions().mode() & 0o777,
            0o644
        );
        // The temp file is renamed, not left beside the target.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn test_uninstall_from_file_writes_through_symlink() {
        // A dotfile manager's layout: the real file lives in a repo and `~/.bashrc`
        // is a link to it. The rewrite must follow the link, not replace it —
        // otherwise the user's rc silently stops tracking their dotfiles.
        let dir = worktrunk::testing::tempdir().unwrap();
        let repo = dir.path().join("dotfiles");
        let home = dir.path().join("home");
        fs::create_dir(&repo).unwrap();
        fs::create_dir(&home).unwrap();
        let real = repo.join("bashrc");
        let link = home.join(".bashrc");
        write_rc(&real);
        std::os::unix::fs::symlink(&real, &link).unwrap();

        uninstall_rc(&link).unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&real).unwrap(), RC_AFTER_UNINSTALL);
        // The temp file was created next to the resolved target, so a rename
        // across filesystems can't silently downgrade to a copy.
        assert_eq!(fs::read_dir(&repo).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn test_uninstall_from_file_leaves_rc_intact_when_write_fails() {
        use std::os::unix::fs::PermissionsExt;
        let dir = worktrunk::testing::tempdir().unwrap();
        let rc = dir.path().join(".bashrc");
        write_rc(&rc);
        let original = fs::read_to_string(&rc).unwrap();
        // Read and traverse still work, so the rewrite gets as far as creating
        // its temp file and fails there — the point a truncate-in-place write
        // would already have emptied the file.
        if !make_directory_unwritable(dir.path()) {
            return;
        }

        let result = uninstall_rc(&rc);

        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            result.is_err(),
            "expected the rewrite to fail in a read-only directory"
        );
        assert_eq!(fs::read_to_string(&rc).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn test_preimage_writes_leave_files_intact_on_io_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = worktrunk::testing::tempdir().unwrap();
        let wrapper = dir.path().join("wt.fish");
        let completion = dir.path().join("completions.fish");
        let wrapper_content = b"# worktrunk shell integration for fish\n";
        let completion_content = b"# previewed completion\n";
        fs::write(&wrapper, wrapper_content).unwrap();
        fs::write(&completion, completion_content).unwrap();
        if !make_directory_unwritable(dir.path()) {
            return;
        }

        let remove_result = remove_config_file(&wrapper, wrapper_content);
        let completion_result = apply_shell_completions(
            vec![CompletionResult {
                shell: Shell::Fish,
                path: completion.clone(),
                action: ConfigAction::WouldAdd,
                preimage: Some(completion_content.to_vec()),
            }],
            &[ConfigureResult {
                shell: Shell::Fish,
                path: dir.path().join("functions/wt.fish"),
                action: ConfigAction::Created,
                config_line: String::new(),
                wrapper_preimage: None,
            }],
            "wt",
        );

        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let remove_error = remove_result.unwrap_err();
        let completion_error = completion_result
            .err()
            .expect("read-only completion directory should reject the write");
        assert!(remove_error.contains("Failed to remove"), "{remove_error}");
        assert!(
            completion_error.contains("Failed to write"),
            "{completion_error}"
        );
        assert_eq!(fs::read(wrapper).unwrap(), wrapper_content);
        assert_eq!(fs::read(completion).unwrap(), completion_content);
    }

    #[cfg(unix)]
    #[test]
    fn test_scan_managed_files_skips_unreadable_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = worktrunk::testing::tempdir().unwrap();
        let root = dir.path();
        let unreadable = root.join("locked.fish");
        fs::write(&unreadable, "function wt\nend\n").unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&unreadable).is_ok() {
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o644)).unwrap();
            std::eprintln!("Skipping - running with elevated privileges");
            return;
        }
        // An unreadable wrapper file is skipped, not surfaced as an error.
        let found = scan_managed_files(root, "fish", is_worktrunk_managed_content);
        // Restore perms so TempDir cleanup can remove the file.
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(found.unwrap().is_empty());
    }
}
