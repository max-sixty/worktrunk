//! Antigravity plugin management and lifecycle hook handler.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use color_print::cformat;
use worktrunk::styling::{eprintln, info_message, progress_message, success_message};

use crate::output::print_json;
use crate::output::prompt::{PromptResponse, prompt_yes_no_preview};

const PLUGIN_SOURCE: &str = "https://github.com/max-sixty/worktrunk/tree/main/plugins/worktrunk";
const PLUGIN_NAME: &str = "worktrunk";

/// Check if the Antigravity CLI (`agy`) is available.
pub(super) fn is_antigravity_available() -> bool {
    // Allow tests to override detection
    if let Ok(val) = std::env::var("WORKTRUNK_TEST_AGY_INSTALLED") {
        return val == "1";
    }
    which::which("agy").is_ok()
}

/// Whether Antigravity lists the worktrunk plugin, or `None` where its answer
/// cannot be read.
///
/// `agy plugin list --json` prints a bare array of plugin objects carrying the
/// `name` the plugin was installed under.
pub(super) fn is_plugin_installed() -> Option<bool> {
    let listed = super::harness_listing("agy", &["plugin", "list", "--json"])?;
    super::listing_names(listed.as_array()?, "name", PLUGIN_NAME)
}

/// Handle `wt config plugins antigravity install`.
pub fn handle_antigravity_install(yes: bool) -> Result<()> {
    require_agy_cli()?;

    // Only a confident `Some(true)` short-circuits. `agy plugin install` replaces
    // an existing install cleanly, so an unreadable list costs a redundant run
    // rather than skipping a missing install.
    if is_plugin_installed() == Some(true) {
        eprintln!("{}", info_message("Plugin already installed"));
        return Ok(());
    }

    if !yes {
        match prompt_yes_no_preview(
            &cformat!("Install Worktrunk plugin for <bold>Antigravity</>?"),
            || {
                let command = format!("agy plugin install {PLUGIN_SOURCE}");
                eprintln!("{}", worktrunk::styling::format_bash_with_gutter(&command));
            },
        )? {
            PromptResponse::Accepted => {}
            PromptResponse::Declined => return Ok(()),
        }
    }

    eprintln!("{}", progress_message("Installing plugin..."));
    super::run_plugin_cli("agy", &["plugin", "install", PLUGIN_SOURCE])?;

    eprintln!("{}", success_message("Plugin installed"));

    Ok(())
}

/// Handle `wt config plugins antigravity uninstall`.
pub fn handle_antigravity_uninstall(yes: bool) -> Result<()> {
    require_agy_cli()?;

    if !yes {
        match prompt_yes_no_preview(
            &cformat!("Uninstall Worktrunk plugin from <bold>Antigravity</>?"),
            || {
                let command = format!("agy plugin uninstall {PLUGIN_NAME}");
                eprintln!("{}", worktrunk::styling::format_bash_with_gutter(&command));
            },
        )? {
            PromptResponse::Accepted => {}
            PromptResponse::Declined => return Ok(()),
        }
    }

    eprintln!("{}", progress_message("Uninstalling plugin..."));
    super::run_plugin_removal(
        "agy",
        &["plugin", "uninstall", PLUGIN_NAME],
        is_plugin_installed,
    )?;

    eprintln!("{}", success_message("Plugin removed"));

    Ok(())
}

/// An Antigravity hook payload received on stdin (protojson camelCase).
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AntigravityHook {
    hook_event_name: AntigravityHookEvent,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    workspace_paths: Vec<PathBuf>,
}

/// Lifecycle events Antigravity sends in `hookEventName`.
#[derive(serde::Deserialize)]
enum AntigravityHookEvent {
    SessionStart,
    PreInvocation,
    PreToolUse,
    PostToolUse,
    PostInvocation,
    Stop,
}

/// Handle `wt config plugins antigravity hook`, the command behind every hook
/// in `plugins/worktrunk/hooks.json`.
///
/// Antigravity runs plugin hooks with the plugin root (`~/.gemini/config/plugins/worktrunk`)
/// as the process working directory and passes the agent's `cwd` and
/// `workspacePaths` in camelCase JSON on stdin. Target resolution tries `cwd`
/// first, then each non-empty `workspacePaths` entry until one resolves to a
/// Git repository, and never falls back to the process working directory.
///
/// - `SessionStart` and `PreInvocation` set 🤖 (working) and print `{}`.
/// - `PreToolUse` (matched to `ask_question` in `hooks.json`) sets 💬 (waiting)
///   and prints `{"decision": "allow"}` so the tool call proceeds.
/// - `Stop` sets 💬 (waiting/idle) and prints `{}`. Antigravity has no
///   `SessionEnd` event, so the marker rests at 💬 after a session closes.
/// - Marker failures never fail the hook.
pub fn handle_antigravity_hook() -> Result<()> {
    let hook: AntigravityHook = serde_json::from_reader(std::io::stdin().lock())
        .context("Failed to parse Antigravity hook payload")?;
    let candidates = hook
        .cwd
        .iter()
        .chain(hook.workspace_paths.iter())
        .map(PathBuf::as_path)
        .filter(|dir| !dir.as_os_str().is_empty());

    let set_first_repo = |marker: &str| {
        for dir in candidates {
            if super::plugins::set_marker(dir, Some(marker)) {
                break;
            }
        }
    };

    match hook.hook_event_name {
        AntigravityHookEvent::SessionStart | AntigravityHookEvent::PreInvocation => {
            set_first_repo("🤖");
            print_json(&serde_json::json!({}))
        }
        AntigravityHookEvent::PreToolUse => {
            set_first_repo("💬");
            print_json(&serde_json::json!({ "decision": "allow" }))
        }
        AntigravityHookEvent::Stop => {
            set_first_repo("💬");
            print_json(&serde_json::json!({}))
        }
        AntigravityHookEvent::PostToolUse | AntigravityHookEvent::PostInvocation => {
            print_json(&serde_json::json!({}))
        }
    }
}

/// Bail if `agy` CLI is not available.
fn require_agy_cli() -> Result<()> {
    if is_antigravity_available() {
        return Ok(());
    }
    bail!("agy CLI not found. Install Antigravity first: https://antigravity.google/download");
}
