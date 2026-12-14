//! GitHub Copilot CLI activity-tracking hooks installation.
//!
//! Installs the embedded hooks configuration under Copilot CLI's user hooks
//! directory at `hooks/worktrunk.json`, which Copilot CLI scans across
//! sessions. `$COPILOT_HOME` overrides the default `~/.copilot` directory.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The hooks configuration, embedded at compile time.
const HOOKS_SOURCE: &str = include_str!("../../../dev/copilot-hooks.json");

/// Resolve the Copilot CLI config directory.
///
/// Mirrors Copilot CLI's own precedence: `$COPILOT_HOME` > `~/.copilot`
/// (`%USERPROFILE%\.copilot` on Windows via `home_dir`). An exported-but-empty
/// `COPILOT_HOME` is treated as unset, and a leading `~` is expanded against
/// the home directory.
fn copilot_home_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var("COPILOT_HOME")
        .ok()
        .filter(|value| !value.is_empty())
    {
        return Ok(worktrunk::path::expand_tilde(Path::new(&path)).into_owned());
    }

    let home = worktrunk::path::home_dir().context("Could not determine home directory")?;
    Ok(home.join(".copilot"))
}

/// Get the target path for the hooks configuration file.
pub fn plugin_path() -> Result<PathBuf> {
    Ok(copilot_home_dir()?.join("hooks").join("worktrunk.json"))
}

/// Check if the hooks file is already installed with current content.
pub fn is_plugin_installed() -> bool {
    plugin_path()
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|content| content == HOOKS_SOURCE)
}

/// Check if a hooks file exists (possibly outdated).
pub fn plugin_file_exists() -> bool {
    plugin_path().map(|p| p.exists()).unwrap_or(false)
}

/// Handle `wt config plugins copilot install`.
pub fn handle_copilot_install(yes: bool) -> Result<()> {
    let target = plugin_path()?;
    super::install_file_plugin("Copilot CLI", &target, HOOKS_SOURCE, yes)
}

/// Handle `wt config plugins copilot uninstall`.
pub fn handle_copilot_uninstall(yes: bool) -> Result<()> {
    let target = plugin_path()?;
    super::uninstall_file_plugin("Copilot CLI", &target, yes)
}
