//! Plugin management commands for AI coding tools.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use color_print::cformat;
use worktrunk::git::{CommandError, Repository, WorktrunkError};
use worktrunk::path::paths_match;
use worktrunk::shell_exec::{Cmd, program_installed};
use worktrunk::styling::{eprintln, info_message, println, progress_message, success_message};

use crate::commands::is_worktree_at_expected_path;
use crate::output::print_json;
use crate::output::prompt::{PromptResponse, prompt_yes_no_preview};

const MARKETPLACE_SOURCE: &str = "max-sixty/worktrunk";
const MARKETPLACE_NAME: &str = "worktrunk";
const PLUGIN_NAME: &str = "worktrunk";
/// `PLUGIN@MARKETPLACE` selector `claude plugin uninstall` takes, and the
/// `id` Claude Code lists the plugin under.
const PLUGIN_SELECTOR: &str = "worktrunk@worktrunk";

/// Get the Claude Code config directory.
///
/// This locates `settings.json`, the one Claude Code file wt reads. It reads
/// that file because it writes it: `install-statusline` merges the
/// `statusLine` key in, and Claude Code has no command that reports the
/// setting back. Everything else wt wants to know about a harness it asks the
/// harness (see [`super::harness_listing`]).
///
/// Honors `CLAUDE_CONFIG_DIR`, which Claude Code uses to relocate its config
/// away from the default `~/.claude`. A leading `~` in the value is expanded
/// against the home directory; the shell normally expands it before the
/// variable is set, so a literal `~` only reaches us when the variable is set
/// in a non-shell context.
fn claude_config_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR")
        && !dir.is_empty()
    {
        if dir == "~" {
            return worktrunk::path::home_dir();
        }
        if let Ok(rest) = Path::new(&dir).strip_prefix("~") {
            return worktrunk::path::home_dir().map(|home| home.join(rest));
        }
        return Some(PathBuf::from(dir));
    }
    // Claude Code defaults to os.homedir(): USERPROFILE on Windows, not HOME.
    worktrunk::path::home_dir().map(|home| home.join(".claude"))
}

/// Whether Claude Code's statusline runs worktrunk's.
///
/// The question is which subcommand the configured command invokes, so it's
/// asked of the adjacent tokens `list statusline` — the binary answers the
/// same whether it's `wt`, `git-wt`, or an absolute path. Matching on the
/// binary alone accepted any command that merely spelled `wt ` somewhere
/// (`newt status`), which reported a foreign statusline as worktrunk's and
/// left `install-statusline` refusing to install.
pub(super) fn is_statusline_configured() -> bool {
    let Some(config_dir) = claude_config_dir() else {
        return false;
    };

    let settings_file = config_dir.join("settings.json");
    let Ok(content) = std::fs::read_to_string(&settings_file) else {
        return false;
    };

    let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) else {
        return false;
    };

    json.get("statusLine")
        .and_then(|s| s.get("command"))
        .and_then(|c| c.as_str())
        .is_some_and(|cmd| {
            let tokens: Vec<&str> = cmd.split_whitespace().collect();
            tokens.windows(2).any(|pair| pair == ["list", "statusline"])
        })
}

/// Handle `wt config plugins claude install`
pub fn handle_claude_install(yes: bool) -> anyhow::Result<()> {
    require_claude_cli()?;

    // Only a confident `Some(true)` short-circuits. The install below is
    // idempotent — Claude Code answers an already-added marketplace and an
    // already-installed plugin with a success — so an answer wt could not
    // read costs a redundant run rather than a wrong one.
    if is_plugin_installed() == Some(true) {
        eprintln!("{}", info_message("Plugin already installed"));
        return Ok(());
    }

    if !yes {
        match prompt_yes_no_preview(
            &cformat!("Install Worktrunk plugin for <bold>Claude Code</>?"),
            || {
                let command = format!(
                    "claude plugin install {PLUGIN_NAME} --marketplace {MARKETPLACE_SOURCE}"
                );
                eprintln!("{}", worktrunk::styling::format_bash_with_gutter(&command));
            },
        )? {
            PromptResponse::Accepted => {}
            PromptResponse::Declined => return Ok(()),
        }
    }

    // `--marketplace` adds the marketplace first when Claude Code doesn't
    // have it yet (Claude Code 2.1.292 and later).
    eprintln!("{}", progress_message("Installing plugin..."));
    super::run_plugin_cli(
        "claude",
        &[
            "plugin",
            "install",
            PLUGIN_NAME,
            "--marketplace",
            MARKETPLACE_SOURCE,
        ],
    )?;

    eprintln!("{}", success_message("Plugin installed"));

    Ok(())
}

/// Handle `wt config plugins claude uninstall`
pub fn handle_claude_uninstall(yes: bool) -> anyhow::Result<()> {
    require_claude_cli()?;

    if !yes {
        match prompt_yes_no_preview(
            &cformat!("Uninstall Worktrunk plugin from <bold>Claude Code</>?"),
            || {
                let commands = format!(
                    "claude plugin uninstall {PLUGIN_SELECTOR}\nclaude plugin marketplace remove {MARKETPLACE_NAME}"
                );
                eprintln!("{}", worktrunk::styling::format_bash_with_gutter(&commands));
            },
        )? {
            PromptResponse::Accepted => {}
            PromptResponse::Declined => return Ok(()),
        }
    }

    // Both steps run unconditionally, each tolerating only the absence Claude
    // Code itself reports. Skipping a step on a reader's say-so instead would
    // put the decision before the command rather than after it, and the two
    // halves come apart: an uninstall that removed the plugin and then failed
    // on the marketplace leaves one gone and one behind.
    eprintln!("{}", progress_message("Uninstalling plugin..."));
    super::run_plugin_removal(
        "claude",
        &["plugin", "uninstall", PLUGIN_SELECTOR],
        is_plugin_installed,
    )?;

    eprintln!(
        "{}",
        progress_message("Removing Claude Code plugin marketplace...")
    );
    super::run_plugin_removal(
        "claude",
        &["plugin", "marketplace", "remove", MARKETPLACE_NAME],
        is_marketplace_configured,
    )?;

    eprintln!("{}", success_message("Plugin & marketplace removed"));

    Ok(())
}

/// A Claude Code hook payload, by the event the plugin's hook command
/// received. Each variant carries only the fields its handler reads.
#[derive(serde::Deserialize)]
#[serde(tag = "hook_event_name")]
enum ClaudeHook {
    UserPromptSubmit {},
    Notification {},
    PreToolUse(Asker),
    PostToolBatch(Asker),
    PermissionRequest(PermissionRequest),
    Stop {},
    StopFailure {},
    Interrupt {},
    SessionEnd {},
    WorktreeCreate {
        name: String,
        #[serde(default)]
        cwd: PathBuf,
    },
    WorktreeRemove {
        worktree_path: PathBuf,
    },
}

/// Whose turn an event belongs to: the session, or one of its subagents.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Asker {
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    agent_id: Option<String>,
}

/// The fields of a `PermissionRequest` payload the approval reads, and who is
/// asking. Each defaults, so a payload missing one declines rather than failing
/// the hook.
#[derive(serde::Deserialize)]
struct PermissionRequest {
    #[serde(flatten)]
    asker: Asker,
    #[serde(default)]
    tool_name: String,
    #[serde(default)]
    cwd: PathBuf,
    #[serde(default)]
    tool_input: serde_json::Value,
}

/// Handle `wt config plugins claude hook`, the command behind every hook in
/// the plugin's `hooks/hooks.json`.
///
/// Claude Code pipes each hook's payload to stdin; `hook_event_name` picks the
/// action. Keeping the logic here rather than in the hook commands leaves each
/// command a literal path and literal arguments, which Anthropic's plugin
/// directory requires, and needs no `jq`.
///
/// - Activity markers resolve against `CLAUDE_PROJECT_DIR`, the directory the
///   session launched in, so a shell `cd` during a turn can't retarget them to
///   another repository (#3921). A marker failure never fails the hook.
/// - No event says that a permission prompt or a question was answered. The
///   marker returns to 🤖 at the `PostToolBatch` that follows, once the tool
///   calls that waited have finished, so a long command keeps 💬 until it ends.
///   Only a batch from an [`Asker`] noted in the marker does this: another
///   subagent's batch must not hide a prompt, nor one that outlives the turn
///   mark it working. `Notification` leaves the note be, since Claude Code also
///   sends one about the prompt, some seconds in.
/// - `PermissionRequest` approves an `EnterWorktree` into a worktrunk-managed
///   worktree (see [`approves_enter_worktree`]) and otherwise marks the
///   session 💬 while the dialog waits. One hook does both because Claude Code
///   runs every matching hook in parallel.
/// - `WorktreeCreate` runs `wt switch --create` in the payload's `cwd`, the
///   directory the session is working in, which a `cd` and `EnterWorktree`
///   may have moved into another repository since launch (#4979), or in
///   `CLAUDE_PROJECT_DIR` when that `cwd` is in no repository (#3453). It prints
///   the new worktree's path, resolved through symlinks, which Claude Code
///   reads as the hook's answer. A name whose branch already exists switches
///   to it without `--create`, since Claude Code fires the hook again when
///   `claude --worktree <name>` reopens a kept worktree (#4486). A failure
///   exits nonzero with nothing on stdout (#3545).
/// - `WorktreeRemove` resolves against the worktree path Claude Code hands
///   over, never `CLAUDE_PROJECT_DIR`: the `claude agents` view spans
///   repositories, so no single project dir is right for every session
///   (#3754). It never force-deletes, since Claude Code fires it on session
///   exit for any clean worktree (#2939).
///
/// Worktree actions run this `wt` binary again with the command a user would
/// type. Marker actions write through the discovered repository directly.
pub fn handle_claude_hook() -> anyhow::Result<()> {
    let hook: ClaudeHook = serde_json::from_reader(std::io::stdin().lock())
        .context("Failed to parse Claude Code hook payload")?;
    let project_dir = match std::env::var_os("CLAUDE_PROJECT_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => std::env::current_dir().context("Failed to read the current directory")?,
    };

    match hook {
        ClaudeHook::UserPromptSubmit {} => {
            set_marker(&project_dir, Some("🤖"));
            Ok(())
        }
        ClaudeHook::PreToolUse(asker) => {
            mark_prompt(&project_dir, asker);
            Ok(())
        }
        ClaudeHook::PostToolBatch(asker) => {
            resume_after_prompt(&project_dir, &asker);
            Ok(())
        }
        ClaudeHook::Notification {} => {
            if pending_prompts(&project_dir).is_empty() {
                set_marker(&project_dir, Some("💬"));
            }
            Ok(())
        }
        ClaudeHook::Stop {} => {
            mark_turn_ended(&project_dir);
            Ok(())
        }
        ClaudeHook::StopFailure {} | ClaudeHook::Interrupt {} => {
            set_marker(&project_dir, Some("💬"));
            Ok(())
        }
        ClaudeHook::SessionEnd {} => {
            set_marker(&project_dir, None);
            Ok(())
        }
        ClaudeHook::PermissionRequest(request) => {
            // A payload `wt` can't resolve, such as a `cwd` in no repository,
            // declines, leaving the dialog.
            if approves_enter_worktree(&request).unwrap_or(false) {
                return print_allow_decision();
            }
            mark_prompt(&project_dir, request.asker);
            Ok(())
        }
        ClaudeHook::WorktreeCreate { name, cwd } => {
            // A payload `cwd` in no repository, such as after a shell `cd` out of
            // it (#3453), or no `cwd` at all, falls back to the launch directory.
            let dir = if !cwd.as_os_str().is_empty() && Repository::at(&cwd).is_ok() {
                cwd
            } else {
                project_dir
            };
            // A directory no repository resolves from falls through to
            // `--create`, which reports wt's own error.
            let exists = Repository::at(&dir)
                .and_then(|repo| repo.branch(&name).exists_locally())
                .unwrap_or(false);
            let mut args = vec!["switch"];
            if !exists {
                args.push("--create");
            }
            args.extend([name.as_str(), "--no-cd", "--format=json"]);
            let stdout = run_wt(Cmd::new(wt_binary()?).args(args).current_dir(&dir))?;
            let created: serde_json::Value = serde_json::from_slice(&stdout)
                .context("Failed to parse `wt switch --format=json` output")?;
            let path = created["path"]
                .as_str()
                .context("`wt switch --format=json` output has no `path`")?;
            // Claude Code refuses an answer that goes through a symlink inside
            // the project, and a templated `worktree-path` can (#4812).
            let path = dunce::canonicalize(path)
                .with_context(|| format!("Failed to resolve worktree path {path}"))?;
            println!("{}", path.display());
            Ok(())
        }
        ClaudeHook::WorktreeRemove { worktree_path } => {
            // Already gone, or never a worktree: nothing for wt to remove.
            if !worktree_path.join(".git").exists() {
                return Ok(());
            }
            let path = worktree_path.to_string_lossy();
            run_wt(Cmd::new(wt_binary()?).args([
                "-C",
                path.as_ref(),
                "remove",
                "--foreground",
                path.as_ref(),
            ]))?;
            Ok(())
        }
    }
}

/// Handle `wt config plugins claude approve-enter-worktree`, the
/// `PermissionRequest` hook of plugin copies installed before
/// [`handle_claude_hook`] existed. Marketplace installs don't update on their
/// own, so those copies keep calling it: it prints the allow decision, or exits
/// 1 so their hook command's `||` sets the 💬 marker.
pub fn handle_claude_approve_enter_worktree() -> anyhow::Result<()> {
    let request: PermissionRequest = serde_json::from_reader(std::io::stdin().lock())
        .context("Failed to parse PermissionRequest payload")?;
    if approves_enter_worktree(&request)? {
        return print_allow_decision();
    }
    Err(WorktrunkError::AlreadyDisplayed.into())
}

/// Prints the `PermissionRequest` decision that allows the call.
fn print_allow_decision() -> anyhow::Result<()> {
    print_json(&serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PermissionRequest",
            "decision": { "behavior": "allow" },
        }
    }))
}

/// Sets or clears the activity marker in the given worktree directory.
/// Returns `true` when `dir` resolved to a Git repository (even if detached),
/// and `false` otherwise. Marker failures never fail a hook.
///
/// Claude Code runs the marker events as async hooks, so it no longer waits for
/// one write before starting the next event's hook, and every worktree's
/// sessions share the repository's `config.lock`. A write that finds the lock
/// held retries briefly instead of dropping the marker. Writes are not
/// ordered: within a session the events arrive far apart, and an
/// out-of-order write is corrected by the next event.
pub(super) fn set_marker(dir: &Path, marker: Option<&str>) -> bool {
    let Ok(repo) = Repository::at(dir) else {
        return false;
    };
    let _ = retry_on_config_lock(|| write_marker(&repo, marker.map(marker_value)));
    true
}

fn marker_value(marker: &str) -> serde_json::Value {
    serde_json::json!({
        "marker": marker,
        "set_at": worktrunk::utils::epoch_now(),
    })
}

/// Writes or clears the marker of the branch checked out in `repo`, if any.
fn write_marker(repo: &Repository, value: Option<serde_json::Value>) -> anyhow::Result<()> {
    let Some(key) = marker_key(repo)? else {
        return Ok(());
    };
    match value {
        Some(value) => repo.set_config(&key, &value.to_string()),
        None => repo.unset_config(&key).map(|_| ()),
    }
}

fn marker_key(repo: &Repository) -> anyhow::Result<Option<String>> {
    let branch = repo.current_worktree().branch()?;
    Ok(branch.map(|branch| format!("worktrunk.state.{branch}.marker")))
}

/// Marks a session 💬 while a prompt holds up `asker`, adding them to those the
/// marker already notes. Other marker writes replace the note.
fn mark_prompt(dir: &Path, asker: Asker) {
    let _ = retry_on_config_lock(|| {
        let mut waiting = pending_prompts(dir);
        if !waiting.contains(&asker) {
            waiting.push(asker.clone());
        }
        write_waiting(dir, "💬", &waiting)
    });
}

/// Who [`mark_prompt`] noted in the marker of the worktree at `dir`.
fn pending_prompts(dir: &Path) -> Vec<Asker> {
    let read = || {
        let repo = Repository::at(dir).ok()?;
        let stored = repo.config_value(&marker_key(&repo).ok()??).ok()??;
        let stored: serde_json::Value = serde_json::from_str(&stored).ok()?;
        serde_json::from_value(stored.get("prompts")?.clone()).ok()
    };
    read().unwrap_or_default()
}

/// Writes `marker` with `waiting` noted beside it.
fn write_waiting(dir: &Path, marker: &str, waiting: &[Asker]) -> anyhow::Result<()> {
    let mut value = marker_value(marker);
    if !waiting.is_empty() {
        value["prompts"] = serde_json::to_value(waiting)?;
    }
    write_marker(&Repository::at(dir)?, Some(value))
}

/// Marks a session 💬 at the end of its turn, keeping the note of its background
/// subagents, whose prompts outlast the turn.
fn mark_turn_ended(dir: &Path) {
    let _ = retry_on_config_lock(|| {
        let mut waiting = pending_prompts(dir);
        waiting.retain(|asker| asker.agent_id.is_some());
        write_waiting(dir, "💬", &waiting)
    });
}

/// Takes `asker` off the note, and marks the session 🤖 if nobody else on it
/// waits. Read again on each attempt, since the turn can end while the write
/// waits for the lock.
fn resume_after_prompt(dir: &Path, asker: &Asker) {
    let _ = retry_on_config_lock(|| {
        let mut waiting = pending_prompts(dir);
        let noted = waiting.len();
        waiting.retain(|other| other != asker);
        if waiting.len() == noted {
            return Ok(());
        }
        let marker = if waiting.is_empty() { "🤖" } else { "💬" };
        write_waiting(dir, marker, &waiting)
    });
}

/// Runs a `git config` write, retrying while another writer holds
/// `config.lock`. Git exits with -1 when it cannot take the lock (255 on Unix).
///
/// Git 2.56 waits for the lock itself, for `core.configLockTimeout` (1s by
/// default); older Gits fail at once. Retrying until the same 1s deadline gives
/// older Gits Git's own default and adds no wait on top of a newer Git's.
///
/// Every agent integration's marker write goes through this: Claude Code's and
/// Antigravity's via [`set_marker`], and the Codex, Copilot CLI, OpenCode, Pi
/// and oh-my-pi hooks via `wt config state marker set` / `clear`.
pub(super) fn retry_on_config_lock(
    write: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    retry_on_config_lock_within(std::time::Duration::from_secs(1), write)
}

fn retry_on_config_lock_within(
    budget: std::time::Duration,
    mut write: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    const DELAY: std::time::Duration = std::time::Duration::from_millis(25);
    let deadline = std::time::Instant::now() + budget;
    loop {
        match write() {
            Err(err)
                if std::time::Instant::now() < deadline
                    && err
                        .chain()
                        .find_map(|e| e.downcast_ref::<CommandError>())
                        .is_some_and(|e| matches!(e.exit_code, Some(255 | -1))) =>
            {
                std::thread::sleep(DELAY);
            }
            result => return result,
        }
    }
}

/// The running `wt` binary, which the hook runs again for each action.
fn wt_binary() -> anyhow::Result<String> {
    let exe = std::env::current_exe().context("Failed to resolve wt binary path")?;
    Ok(exe.to_string_lossy().into_owned())
}

/// Runs `cmd`, passing its stderr through, and returns its stdout. A failure
/// exits with the child's status, its own error already on stderr.
fn run_wt(cmd: Cmd) -> anyhow::Result<Vec<u8>> {
    let output = cmd.run().context("Failed to run wt")?;
    std::io::stderr()
        .write_all(&output.stderr)
        .context("Failed to write wt's stderr")?;
    if !output.status.success() {
        let exit = WorktrunkError::from_child_status(&output.status, None);
        return Err(anyhow::Error::from(exit).context(WorktrunkError::AlreadyDisplayed));
    }
    Ok(output.stdout)
}

/// Whether a `PermissionRequest` is an `EnterWorktree` the plugin approves.
///
/// Claude Code confirms an `EnterWorktree` into any worktree outside its own
/// `.claude/worktrees/`, which in worktrunk's layout is every worktree, and a
/// background session waits at that dialog until someone attaches. This
/// extends Claude Code's exemption to worktrunk's managed location: the call's
/// `path` names a worktree of the repository the payload's `cwd` is in,
/// sitting at the path the `worktree-path` template gives its branch.
fn approves_enter_worktree(request: &PermissionRequest) -> anyhow::Result<bool> {
    if request.tool_name != "EnterWorktree" {
        return Ok(false);
    }
    let Some(path) = request.tool_input.get("path").and_then(|p| p.as_str()) else {
        return Ok(false);
    };
    let path = request.cwd.join(path);
    let repo = Repository::at(&request.cwd)?;
    let config = repo.user_config();
    Ok(repo
        .list_worktrees()?
        .iter()
        .any(|wt| paths_match(&wt.path, &path) && is_worktree_at_expected_path(wt, &repo, config)))
}

/// Whether Claude Code lists the worktrunk plugin, or `None` where its answer
/// cannot be read.
///
/// `claude plugin list --json` prints a bare array of plugin objects whose
/// `id` is the same `PLUGIN@MARKETPLACE` selector the install and uninstall
/// commands take.
pub(super) fn is_plugin_installed() -> Option<bool> {
    let listed = super::harness_listing("claude", &["plugin", "list", "--json"])?;
    super::listing_names(listed.as_array()?, "id", PLUGIN_SELECTOR)
}

/// Whether Claude Code lists the worktrunk marketplace, or `None` where its
/// answer cannot be read.
///
/// `claude plugin marketplace list --json` prints a bare array of marketplace
/// objects where Codex nests its own under `marketplaces`.
pub(super) fn is_marketplace_configured() -> Option<bool> {
    let listed = super::harness_listing("claude", &["plugin", "marketplace", "list", "--json"])?;
    super::listing_names(listed.as_array()?, "name", MARKETPLACE_NAME)
}

/// Handle `wt config plugins claude install-statusline`
pub fn handle_claude_install_statusline(yes: bool) -> anyhow::Result<()> {
    if is_statusline_configured() {
        eprintln!("{}", info_message("Statusline already configured"));
        return Ok(());
    }

    let settings_path = require_settings_path()?;

    if !yes {
        match prompt_yes_no_preview(
            &cformat!("Configure statusline for <bold>Claude Code</>?"),
            || {
                eprintln!(
                    "{}",
                    worktrunk::styling::format_with_gutter(
                        r#"{
  "statusLine": {
    "type": "command",
    "command": "wt list statusline --format=claude-code"
  }
}"#,
                        None,
                    )
                );
            },
        )? {
            PromptResponse::Accepted => {}
            PromptResponse::Declined => return Ok(()),
        }
    }

    // Ensure parent directory exists
    if let Some(parent) = settings_path.parent() {
        std::fs::create_dir_all(parent).context("Failed to create Claude Code config directory")?;
    }

    // Read existing settings or start with empty object
    let mut settings: serde_json::Map<String, serde_json::Value> = if settings_path.exists() {
        let content =
            std::fs::read_to_string(&settings_path).context("Failed to read settings.json")?;
        if content.trim().is_empty() {
            serde_json::Map::new()
        } else {
            serde_json::from_str(&content).context("Failed to parse settings.json")?
        }
    } else {
        serde_json::Map::new()
    };

    // Merge in the statusLine config
    settings.insert(
        "statusLine".to_string(),
        serde_json::json!({
            "type": "command",
            "command": "wt list statusline --format=claude-code"
        }),
    );

    let json = serde_json::to_string_pretty(&settings).context("Failed to serialize settings")?;
    worktrunk::utils::write_atomically(&settings_path, &(json + "\n"))
        .context("Failed to write settings.json")?;

    eprintln!("{}", success_message("Statusline configured"));

    Ok(())
}

/// Get the path to Claude Code's `settings.json` (under `CLAUDE_CONFIG_DIR` or
/// `~/.claude`), or bail if the config directory can't be determined
fn require_settings_path() -> anyhow::Result<PathBuf> {
    let Some(config_dir) = claude_config_dir() else {
        bail!("Could not determine Claude Code config directory");
    };
    Ok(config_dir.join("settings.json"))
}

/// Bail if `claude` CLI is not available
fn require_claude_cli() -> anyhow::Result<()> {
    if program_installed("claude") {
        return Ok(());
    }
    bail!("claude CLI not found. Install Claude Code first: https://code.claude.com/docs/en/setup");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn git_failure(exit_code: i32) -> anyhow::Error {
        anyhow::Error::from(CommandError {
            program: "git".into(),
            args: vec!["config".into()],
            stderr: String::new(),
            stdout: String::new(),
            exit_code: Some(exit_code),
            signal: None,
        })
        .context("Failed to set config")
    }

    #[test]
    fn retries_a_locked_write_until_it_succeeds() {
        let mut attempts = 0;
        let result = retry_on_config_lock_within(Duration::from_secs(10), || {
            attempts += 1;
            if attempts < 3 {
                Err(git_failure(255))
            } else {
                Ok(())
            }
        });
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(attempts, 3);
    }

    #[test]
    fn retries_windows_lock_exit_code() {
        let mut attempts = 0;
        let result = retry_on_config_lock_within(Duration::from_secs(10), || {
            attempts += 1;
            if attempts < 2 {
                Err(git_failure(-1))
            } else {
                Ok(())
            }
        });
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(attempts, 2);
    }

    #[test]
    fn returns_other_failures_at_once() {
        let failures: [fn() -> anyhow::Error; 2] =
            [|| git_failure(1), || anyhow::anyhow!("not a git failure")];
        for err in failures {
            let mut attempts = 0;
            let result = retry_on_config_lock_within(Duration::from_secs(10), || {
                attempts += 1;
                Err(err())
            });
            assert!(result.is_err());
            assert_eq!(attempts, 1);
        }
    }

    #[test]
    fn gives_up_at_the_deadline() {
        let budget = Duration::from_millis(100);
        let start = Instant::now();
        let mut attempts = 0;
        let result = retry_on_config_lock_within(budget, || {
            attempts += 1;
            Err(git_failure(255))
        });
        let err = result.unwrap_err();
        assert_eq!(
            CommandError::find_in(&err).and_then(|e| e.exit_code),
            Some(255)
        );
        assert!(attempts > 1, "attempts: {attempts}");
        assert!(start.elapsed() >= budget);
    }
}
