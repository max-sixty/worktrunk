mod config;
mod hook;
mod list;
mod step;

pub(crate) use config::{
    ApprovalsCommand, CacheAction, CiStatusAction, ConfigAliasCommand, ConfigCommand,
    ConfigPluginsAntigravityCommand, ConfigPluginsClaudeCommand, ConfigPluginsCodexCommand,
    ConfigPluginsCommand, ConfigPluginsCopilotCommand, ConfigPluginsOmpCommand,
    ConfigPluginsOpencodeCommand, ConfigPluginsPiCommand, ConfigShellCommand, DefaultBranchAction,
    GlobalFormatFlag, HintsAction, LogsAction, MarkerAction, PreviousBranchAction, StateCommand,
    StateWrite, VarsAction,
};
pub(crate) use hook::{HOOK_TYPE_NAMES, HookCommand, HookOptions, parse_hook_type};
pub(crate) use list::ListSubcommand;
pub(crate) use step::StepCommand;

use clap::builder::styling::{AnsiColor, Color, Styles};
use clap::{Args, Command, CommandFactory, Parser, Subcommand, ValueEnum};
use std::ffi::OsString;
use std::sync::OnceLock;

use crate::commands::Shell;

/// Reject an empty (or whitespace-only) branch-name argument.
///
/// The `value_parser` for every branch-name argument. Without it, `--branch=`
/// (or a bare empty positional) flows downstream as an empty branch name and
/// surfaces as a garbled diagnostic — `Branch  has no worktree` /
/// `wt switch ''`. Rejecting it at the parse boundary yields a clear usage
/// error instead.
pub(crate) fn non_empty_branch(s: &str) -> Result<String, String> {
    if s.trim().is_empty() {
        Err("branch name cannot be empty".to_string())
    } else {
        Ok(s.to_string())
    }
}

/// Parse KEY=VALUE string for `wt config state vars set`.
///
/// Like `parse_key_val`, but without hyphen→underscore canonicalization.
/// Key validation is deferred to `validate_vars_key` in the command handler.
pub(super) fn parse_vars_assignment(s: &str) -> Result<(String, String), String> {
    let (key, value) = s
        .split_once('=')
        .ok_or_else(|| format!("invalid KEY=VALUE: no `=` found in `{s}`"))?;
    if key.is_empty() {
        return Err("invalid KEY=VALUE: key cannot be empty".to_string());
    }
    Ok((key.to_string(), value.to_string()))
}

/// Custom styles for help output - matches worktrunk's color scheme
pub(crate) fn help_styles() -> Styles {
    Styles::styled()
        .header(
            anstyle::Style::new()
                .bold()
                .fg_color(Some(Color::Ansi(AnsiColor::Green))),
        )
        .usage(
            anstyle::Style::new()
                .bold()
                .fg_color(Some(Color::Ansi(AnsiColor::Green))),
        )
        .literal(
            anstyle::Style::new()
                .bold()
                .fg_color(Some(Color::Ansi(AnsiColor::Cyan))),
        )
        .placeholder(anstyle::Style::new().fg_color(Some(Color::Ansi(AnsiColor::Cyan))))
        .error(
            anstyle::Style::new()
                .bold()
                .fg_color(Some(Color::Ansi(AnsiColor::Red))),
        )
        .valid(
            anstyle::Style::new()
                .bold()
                .fg_color(Some(Color::Ansi(AnsiColor::Green))),
        )
        .invalid(
            anstyle::Style::new()
                .bold()
                .fg_color(Some(Color::Ansi(AnsiColor::Yellow))),
        )
}

/// Default command name for worktrunk
const DEFAULT_COMMAND_NAME: &str = "wt";

/// Help template for commands
const HELP_TEMPLATE: &str = "\
{before-help}{name} - {about-with-newline}
Usage: {usage}

{all-args}{after-help}";

/// Shell variants for usage and missing-argument errors, shared by the shell
/// argument declarations. Clap's ValueEnum shows possible values in help but
/// does not include them in the usage placeholder by default.
fn shell_value_name() -> &'static str {
    static CACHE: OnceLock<String> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            Shell::value_variants()
                .iter()
                .filter_map(|v| v.to_possible_value())
                .map(|v| v.get_name().to_owned())
                .collect::<Vec<_>>()
                .join("|")
        })
        .as_str()
}

/// Build a clap Command for Cli with the shared help template applied recursively.
pub(crate) fn build_command() -> Command {
    apply_help_template_recursive(Cli::command(), DEFAULT_COMMAND_NAME)
}

/// Parent commands whose subcommands can be suggested for unrecognized top-level commands.
const NESTED_COMMAND_PARENTS: &[&str] = &["step", "hook"];

/// Check if an unrecognized subcommand matches a nested subcommand.
///
/// Returns the full command path if found, e.g., "wt step squash" for "squash".
pub(crate) fn suggest_nested_subcommand(cmd: &Command, unknown: &str) -> Option<String> {
    for parent in NESTED_COMMAND_PARENTS {
        if let Some(parent_cmd) = cmd.get_subcommands().find(|c| c.get_name() == *parent)
            && parent_cmd
                .get_subcommands()
                .any(|s| s.get_name() == unknown)
        {
            return Some(format!("wt {parent} {unknown}"));
        }
    }
    // Hook types aren't clap subcommands of `hook` (they're caught by
    // `external_subcommand`), so the structural search above misses them.
    // Check the canonical name list directly so `wt pre-merge` → `wt hook
    // pre-merge` still suggests correctly.
    if HOOK_TYPE_NAMES.contains(&unknown) {
        return Some(format!("wt hook {unknown}"));
    }
    None
}

fn apply_help_template_recursive(mut cmd: Command, path: &str) -> Command {
    cmd = cmd.help_template(HELP_TEMPLATE).display_name(path);

    // `wt config state` parents share their `--format` with every action. The
    // writes refuse it (`guard_format_on_write`), so their help leaves it out.
    // Clap copies a global argument only to subcommands without one of that id.
    let global_format = cmd
        .get_arguments()
        .find(|arg| arg.get_id() == "format" && arg.is_global_set())
        .cloned();
    if let Some(format) = global_format {
        for sub in cmd.get_subcommands_mut() {
            if matches!(sub.get_name(), "set" | "clear") {
                *sub = std::mem::take(sub).arg(format.clone().hide(true));
            }
        }
    }

    for sub in cmd.get_subcommands_mut() {
        let sub_cmd = std::mem::take(sub);
        let sub_path = format!("{} {}", path, sub_cmd.get_name());
        let sub_cmd = apply_help_template_recursive(sub_cmd, &sub_path);
        *sub = sub_cmd;
    }
    cmd
}

/// Get the version string for display.
///
/// Returns the git describe version if available (e.g., "v0.8.5-3-gabcdef"),
/// otherwise falls back to the cargo package version (e.g., "0.8.5").
pub(crate) fn version_str() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        // `option_env!`, not `env!`: when building from the crates.io package
        // archive there is no git worktree, so the build script can't set
        // `VERGEN_GIT_DESCRIBE` and the variable is undefined at compile time.
        // `env!` fails to compile in that case (see #3123); `option_env!`
        // yields `None` and we fall back to the cargo package version.
        resolve_version(
            option_env!("VERGEN_GIT_DESCRIBE"),
            env!("CARGO_PKG_VERSION"),
        )
    })
}

/// Choose between the git-describe version and the cargo package version.
///
/// Falls back to `cargo_version` when git describe is absent (`None`, from a
/// non-git build) or a vergen placeholder: `VERGEN_UNAVAILABLE` when a build
/// with `VERGEN_IDEMPOTENT` has no git history, or `VERGEN_IDEMPOTENT_OUTPUT`
/// from vergen before 10.1.
fn resolve_version(git_version: Option<&str>, cargo_version: &str) -> String {
    match git_version {
        Some(git_version) if !git_version.starts_with("VERGEN_") => git_version.to_string(),
        _ => cargo_version.to_string(),
    }
}

/// Output format for commands with text + JSON modes (e.g., `wt switch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum SwitchFormat {
    Text,
    Json,
}

/// Output format for `wt list` and `wt config state get` (table or JSON).
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum OutputFormat {
    Table,
    Json,
}

/// Output format for `wt list statusline`, including the Claude Code mode.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum StatuslineFormat {
    Table,
    Json,
    /// Claude Code statusline mode (reads context from stdin)
    #[value(name = "claude-code")]
    ClaudeCode,
}

#[derive(Parser)]
#[command(name = "wt")]
#[command(about = "Git worktree management for parallel AI agent workflows", long_about = None)]
#[command(version = version_str())]
#[command(disable_help_subcommand = true)]
#[command(styles = help_styles())]
#[command(arg_required_else_help = true)]
// Disable clap's text wrapping - we handle wrapping in the markdown renderer.
// This prevents clap from breaking markdown tables by wrapping their rows.
#[command(term_width = 0)]
#[command(after_long_help = "\
Getting started

  wt switch --create feature    # Create worktree and branch
  wt switch feature             # Switch to worktree
  wt list                       # Show all worktrees
  wt remove                     # Remove worktree; delete branch if merged

Run `wt config shell install` to set up directory switching.
Run `wt config create` to customize worktree locations.

Docs: https://worktrunk.dev
GitHub: https://github.com/max-sixty/worktrunk")]
pub(crate) struct Cli {
    /// Working directory for this command
    #[arg(
        short = 'C',
        global = true,
        value_name = "path",
        display_order = 100,
        help_heading = "Global Options"
    )]
    pub directory: Option<std::path::PathBuf>,

    /// User config file path
    #[arg(
        long,
        global = true,
        value_name = "path",
        display_order = 101,
        help_heading = "Global Options"
    )]
    pub config: Option<std::path::PathBuf>,

    /// Override config with inline TOML, e.g. --config-set list.full=true (repeatable)
    #[arg(
        long = "config-set",
        global = true,
        value_name = "toml",
        display_order = 102,
        help_heading = "Global Options"
    )]
    pub config_override: Vec<String>,

    /// Verbose output (-v: template variables; -vv: debug logs)
    #[arg(
        long,
        short = 'v',
        global = true,
        action = clap::ArgAction::Count,
        display_order = 103,
        help_heading = "Global Options"
    )]
    pub verbose: u8,

    /// Skip approval prompts
    #[arg(
        long,
        short = 'y',
        global = true,
        display_order = 104,
        help_heading = "Global Options"
    )]
    pub yes: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

/// Shared `--no-hooks` / `--no-verify` flags for commands that resolve hook
/// skipping to a plain `bool` (`switch`, `remove`, `step commit`,
/// `step squash`).
///
/// `wt merge` does not flatten this struct: its hooks flag is tri-state
/// (`Option<bool>`, so config `[merge] verify` can still apply) and it carries
/// a positive `--verify` override. It declares its own flags but routes the
/// `--no-verify` deprecation through `crate::warn_no_verify_deprecated`, so the
/// warning text lives in exactly one place.
#[derive(Args)]
pub(crate) struct HookFlags {
    /// Skip hooks
    #[arg(long = "no-hooks", action = clap::ArgAction::SetFalse, default_value_t = true, help_heading = "Automation")]
    pub(crate) verify: bool,

    /// Skip hooks (deprecated alias for --no-hooks)
    #[arg(long = "no-verify", hide = true)]
    pub(crate) no_verify_deprecated: bool,
}

impl HookFlags {
    /// Resolve to the effective verify value, emitting the deprecation warning
    /// once if `--no-verify` was used.
    pub(crate) fn resolve(&self) -> bool {
        if self.no_verify_deprecated {
            crate::warn_no_verify_deprecated();
            false
        } else {
            self.verify
        }
    }
}

/// How a worktree removal runs, shared by `wt remove` and `wt step prune`.
///
/// Each flag means the same thing for one removal as for a bulk one, so prune
/// flattens exactly this set and stays flag-for-flag with `wt remove`. Flags
/// that only make sense for named targets (`-D`, `--force`, positional
/// branches) stay on `RemoveArgs`.
#[derive(Args)]
pub(crate) struct RemovalFlags {
    /// Keep branch after removal
    #[arg(long = "no-delete-branch", overrides_with = "delete_branch")]
    pub(crate) no_delete_branch: bool,

    /// Delete branch after removal (overrides config `[remove] delete-branch = false`)
    #[arg(long = "delete-branch", overrides_with = "no_delete_branch")]
    pub(crate) delete_branch: bool,

    /// Run removal in foreground (block until complete)
    #[arg(long)]
    pub(crate) foreground: bool,

    /// Kill processes started in the worktree \[experimental\]
    ///
    /// Before removal, terminate processes whose working directory is under
    /// the worktree — dev servers, watchers, language servers. Processes
    /// holding a controlling terminal (interactive shells, terminal editors)
    /// are left alone. Unix only.
    #[arg(long)]
    pub(crate) reap: bool,

    #[command(flatten)]
    pub(crate) hooks: HookFlags,
}

impl RemovalFlags {
    /// Whether removals delete the branch: `--[no-]delete-branch` when given,
    /// otherwise `[remove] delete-branch` (default true).
    pub(crate) fn delete_branch(
        &self,
        config: &worktrunk::config::UserConfig,
        project: Option<&worktrunk::config::ProjectId>,
    ) -> bool {
        crate::commands::flag_pair(self.delete_branch, self.no_delete_branch)
            .unwrap_or_else(|| config.remove(project).delete_branch())
    }
}

#[derive(Args)]
pub(crate) struct SwitchArgs {
    /// Branch, worktree path, shortcut, or PR/MR URL
    ///
    /// Opens interactive picker if omitted.
    /// Shortcuts: `^` (default branch), `-` (previous), `@` (current), `pr:{N}` (GitHub PR), `mr:{N}` (GitLab MR)
    #[arg(add = crate::completion::worktree_branch_completer(), value_parser = crate::cli::non_empty_branch)]
    pub(crate) branch: Option<String>,

    /// Include branches without worktrees
    #[arg(long, help_heading = "Picker Options", conflicts_with_all = ["create", "base", "clobber"])]
    pub(crate) branches: bool,

    /// Include remote branches
    #[arg(long, help_heading = "Picker Options", conflicts_with_all = ["create", "base", "clobber"])]
    pub(crate) remotes: bool,

    /// Include open PRs/MRs
    #[arg(long, help_heading = "Picker Options", conflicts_with_all = ["create", "base", "clobber"])]
    pub(crate) prs: bool,

    /// Create a new branch
    #[arg(short = 'c', long, requires = "branch")]
    pub(crate) create: bool,

    /// Base branch
    ///
    /// Defaults to default branch. Supports the same shortcuts as the branch
    /// argument: `^`, `@`, `-`, `pr:{N}`, `mr:{N}`.
    #[arg(short = 'b', long, requires = "branch", add = crate::completion::branch_value_completer(), value_parser = crate::cli::non_empty_branch)]
    pub(crate) base: Option<String>,

    /// Worktree directory for a new worktree \[experimental\]
    ///
    /// Overrides the `worktree-path` template for this worktree. Relative
    /// paths resolve from the current directory, as with `git worktree add`.
    /// The branch keeps its own name; afterwards, switch by branch or by
    /// path.
    #[arg(long, requires = "branch", value_hint = clap::ValueHint::DirPath, conflicts_with_all = ["branches", "remotes", "prs"])]
    pub(crate) path: Option<std::path::PathBuf>,

    /// Program to run after switch
    ///
    /// Runs one external program after switching, with full terminal control.
    /// Arguments after `--` go directly to that program without Worktrunk shell
    /// parsing. Program lookup and argument decoding follow the operating system.
    /// Shell syntax requires an explicit shell, for example
    /// `-x sh -- -c 'npm install && npm test'`. On Windows, shell shims need
    /// their extension (`-x code.cmd`) or an explicit shell such as
    /// `-x cmd.exe -- /C code`.
    ///
    /// Without a branch argument, the interactive picker opens and the
    /// command runs against the selected worktree — so `wt switch -x claude`
    /// picks a worktree, then launches Claude Code there.
    ///
    /// The program starts in the worktree the switch selected, whether or not
    /// your shell follows it there: `--no-cd` governs only the shell.
    ///
    /// Supports [hook template variables](https://worktrunk.dev/hook/#template-variables)
    /// (`{{ branch }}`, `{{ worktree_path }}`, etc.) and filters.
    /// `{{ base }}` and `{{ base_worktree_path }}` describe the source: the
    /// selected base with `--create`, or the invoking worktree when switching
    /// to an existing worktree.
    ///
    /// A variable inside a shell body is substituted before that shell parses
    /// it, so a path with spaces splits into several arguments. Pass it as a
    /// separate argument instead — `sh` binds the first one to `$0`, so the
    /// path arrives as `$1`:
    ///
    /// ```sh
    /// wt switch feature -x sh -- -c 'cd "$1" && npm test' sh '{{ worktree_path }}'
    /// ```
    ///
    /// Especially useful with shell aliases:
    ///
    /// ```sh
    /// alias wsc='wt switch --create -x claude'
    /// wsc feature-branch -- 'Fix GH #322'
    /// ```
    ///
    /// Then `wsc feature-branch` creates the worktree and launches Claude
    /// Code. Arguments after `--` are passed to the command, so
    /// `wsc feature -- 'Fix GH #322'` runs `claude 'Fix GH #322'`,
    /// starting Claude with a prompt.
    ///
    /// Template example: `-x code -- '{{ worktree_path }}'` opens VS Code
    /// at the worktree, `-x tmux -- new -s '{{ branch | sanitize }}'` starts
    /// a tmux session named after the branch.
    #[arg(short = 'x', long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub(crate) execute: Option<String>,

    /// Additional arguments for --execute command (after --)
    ///
    /// Each argument is expanded for templates and passed directly to the program.
    #[arg(last = true, requires = "execute")]
    pub(crate) execute_args: Vec<String>,

    /// Remove stale paths at target
    #[arg(long, requires = "branch")]
    pub(crate) clobber: bool,

    /// Skip directory change after switching
    ///
    /// Hooks still run normally, and an `--execute` program still starts in
    /// the worktree — only your shell stays put, so
    /// `wt switch feature --no-cd -x code -- .` opens the worktree in an
    /// editor and leaves your terminal where it was. Useful when hooks handle
    /// navigation (e.g., tmux workflows) or for CI/automation. Use --cd to
    /// override.
    #[arg(long, overrides_with = "cd")]
    pub(crate) no_cd: bool,

    /// Change directory after switching
    #[arg(long, overrides_with = "no_cd", hide = true)]
    pub(crate) cd: bool,

    #[command(flatten)]
    pub(crate) hooks: HookFlags,

    /// Output format
    ///
    /// JSON prints one structured result to stdout once the switch, including
    /// any --execute command, completes. A worktree created before a later
    /// failure remains in place and is included in the result. Read stdout
    /// even when the exit status is nonzero. Errors, diagnostics, and
    /// --execute output go to stderr. Failure before a result exists and
    /// canceling the interactive picker produce no result.
    /// Background hooks run independently of the result.
    /// Designed for tool integration (e.g., Claude Code WorktreeCreate hooks).
    #[arg(long, default_value = "text", help_heading = "Automation")]
    pub(crate) format: SwitchFormat,
}

#[derive(Args)]
pub(crate) struct ListArgs {
    #[command(subcommand)]
    pub(crate) subcommand: Option<ListSubcommand>,

    /// Output format
    #[arg(long, value_enum, default_value = "table")]
    pub(crate) format: OutputFormat,

    /// Include branches without worktrees
    #[arg(long)]
    pub(crate) branches: bool,

    /// Include remote branches
    #[arg(long)]
    pub(crate) remotes: bool,

    /// Show CI status and LLM summaries
    #[arg(long)]
    pub(crate) full: bool,

    /// Skip per-worktree status, diffs, and CI
    ///
    /// Leaves each worktree's branch, path, commit, and custom columns, and
    /// skips the work behind status, diffs, divergence, the dev-server URL, and
    /// the CI status and summaries that `[list] full` would add. That work
    /// takes most of the listing's time in repos with many worktrees. JSON
    /// omits the skipped fields, and schema 2 reports `collected.minimal`.
    #[arg(long, conflicts_with = "full")]
    pub(crate) minimal: bool,

    /// Show fast info immediately, update with slow info
    ///
    /// Displays local data (branches, paths, status) first, then updates
    /// with remote data (CI, upstream) as it arrives. Use --no-progressive
    /// to force buffered rendering. Auto-enabled for TTY.
    #[arg(long, overrides_with = "no_progressive")]
    pub(crate) progressive: bool,

    /// Force buffered rendering
    #[arg(long = "no-progressive", overrides_with = "progressive", hide = true)]
    pub(crate) no_progressive: bool,
}

#[derive(Args)]
pub(crate) struct RemoveArgs {
    /// Branch name or worktree path [default: current]
    #[arg(add = crate::completion::local_branches_completer(), value_parser = crate::cli::non_empty_branch)]
    pub(crate) branches: Vec<String>,

    #[command(flatten)]
    pub(crate) removal: RemovalFlags,

    /// Delete unmerged branches
    #[arg(short = 'D', long = "force-delete")]
    pub(crate) force_delete: bool,

    /// Force worktree removal
    ///
    /// Remove a dirty worktree, including staged, modified, and untracked
    /// files. Without this flag, removal fails if the worktree has any
    /// uncommitted changes.
    #[arg(short, long)]
    pub(crate) force: bool,

    /// Output format
    ///
    /// JSON prints structured result to stdout after removal completes.
    #[arg(long, default_value = "text", help_heading = "Automation")]
    pub(crate) format: SwitchFormat,
}

#[derive(Args)]
pub(crate) struct MergeArgs {
    /// Branch to merge (defaults to the current branch)
    #[arg(short, long, add = crate::completion::worktree_only_completer(), value_parser = crate::cli::non_empty_branch)]
    pub(crate) branch: Option<String>,

    /// Target branch
    ///
    /// Defaults to default branch.
    #[arg(add = crate::completion::branch_value_completer(), value_parser = crate::cli::non_empty_branch)]
    pub(crate) target: Option<String>,

    /// Force commit squashing
    #[arg(long, overrides_with = "no_squash", hide = true)]
    pub(crate) squash: bool,

    /// Skip commit squashing
    #[arg(long = "no-squash", overrides_with = "squash")]
    pub(crate) no_squash: bool,

    /// Force commit and squash
    #[arg(long, overrides_with = "no_commit", hide = true)]
    pub(crate) commit: bool,

    /// Skip commit and squash
    #[arg(long = "no-commit", overrides_with = "commit")]
    pub(crate) no_commit: bool,

    /// Force rebasing onto target
    #[arg(long, overrides_with = "no_rebase", hide = true)]
    pub(crate) rebase: bool,

    /// Skip rebase; require the target to fast-forward to the resulting tip
    #[arg(long = "no-rebase", overrides_with = "rebase")]
    pub(crate) no_rebase: bool,

    /// Force worktree removal after merge
    #[arg(long, overrides_with = "no_remove", hide = true)]
    pub(crate) remove: bool,

    /// Keep worktree after merge
    #[arg(long = "no-remove", overrides_with = "remove")]
    pub(crate) no_remove: bool,

    /// Create a merge commit (no fast-forward)
    #[arg(long = "no-ff", overrides_with = "ff")]
    pub(crate) no_ff: bool,

    /// Allow fast-forward (default)
    #[arg(long, overrides_with = "no_ff", hide = true)]
    pub(crate) ff: bool,

    /// Force running hooks
    #[arg(long, overrides_with_all = ["no_hooks", "no_verify"], hide = true)]
    pub(crate) verify: bool,

    /// Skip hooks
    #[arg(
        long = "no-hooks",
        overrides_with_all = ["verify", "no_verify"],
        help_heading = "Automation"
    )]
    pub(crate) no_hooks: bool,

    /// Skip hooks (deprecated alias for --no-hooks)
    #[arg(long = "no-verify", overrides_with_all = ["verify", "no_hooks"], hide = true)]
    pub(crate) no_verify: bool,

    /// What to stage before committing [default: all]
    #[arg(long)]
    pub(crate) stage: Option<crate::commands::commit::StageMode>,

    /// Output format
    ///
    /// JSON prints structured result to stdout after merge completes.
    #[arg(long, default_value = "text", help_heading = "Automation")]
    pub(crate) format: SwitchFormat,
}

// Ordering: by "core-ness". Primitive worktree operations first (switch, list,
// remove), then composites built on top (merge), then subcommand namespaces
// (step, hook, config). `remove` is a primitive and more core than `merge`,
// which wraps it. Hidden commands last.
#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Switch to a worktree; create if needed
    #[command(
        after_long_help = r#"Worktrees are addressed by branch name; paths are computed from a configurable template. Unlike `git switch`, this navigates between worktrees rather than changing branches in place.

<!-- demo: wt-switch.gif 1600x900 | Switching to a worktree, creating one, and creating one that launches an agent -->
## Examples

```console
$ wt switch feature-auth           # Switch to worktree
$ wt switch -                      # Previous worktree (like cd -)
$ wt switch --create new-feature   # Create new branch and worktree
$ wt switch --create hotfix --base production
$ wt switch pr:123                 # Switch to PR #123's branch
$ wt switch https://github.com/owner/repo/pull/123   # ...or paste the PR's URL
```

## Creating a branch

The `--create` flag creates a new branch from `--base` — the default branch unless specified. Without `--create`, the branch must already exist. Switching to a remote branch (e.g., `wt switch feature` when only `origin/feature` exists) creates a local tracking branch.

To complete branches from a specific remote, type its prefix before pressing Tab (e.g., `wt switch origin/`).

A new branch tracks the remote branch it starts from only when the two share a name: `--create release --base origin/release` tracks `origin/release`, while `--create feature --base origin/release` gets no upstream. Publish such a branch with `git push --set-upstream origin <branch>`, or set git's `push.autoSetupRemote = true` once.

## Creating worktrees

If the branch already has a worktree, `wt switch` changes directories to it. Otherwise, it creates one:

1. Runs [pre-switch hooks](/hook/#hook-types), blocking until complete
2. Creates worktree at configured path (or at `--path`)
3. Switches to new directory
4. Runs [pre-start hooks](/hook/#hook-types), blocking until complete
5. Spawns [post-start](/hook/#hook-types) and [post-switch hooks](/hook/#hook-types) in the background

```console
$ wt switch feature                        # Existing branch → creates worktree
$ wt switch --create feature               # New branch and worktree
$ wt switch --create fix --base release    # New branch from release
$ wt switch --create temp --no-hooks       # Skip hooks
```

### Custom path [experimental]

`--path` places one worktree outside the `worktree-path` template, keeping the branch name intact:

```console
$ wt switch --create feature/JIRA-1234 --path ../dark-mode
$ wt switch ../dark-mode                   # Switch by path...
$ wt switch feature/JIRA-1234              # ...or by branch
```

Other commands reach it by branch or path as usual. [`wt list`](/list/#worktree) marks it `⚐`, since it isn't at the path its branch implies, and [`wt step relocate`](/step/#wt-step-relocate) offers to move it back to the template path.

## Naming a worktree

Worktrees are addressed by branch name, and every argument that takes one also accepts the path of the worktree itself — resolved after the branch, so a directory never shadows a branch sharing its name. A path names what a branch cannot: a detached worktree, or one of two checkouts of the same branch. Relative paths resolve against `-C` and a leading `~` against the home directory, so a path worktrunk printed can be pasted back.

## Shortcuts

| Shortcut | Meaning |
|----------|---------|
| `^` | Default branch (`main`/`master`) |
| `@` | Current branch/worktree |
| `-` | Previous worktree (like `cd -`) |
| `pr:{N}` | GitHub PR #N's branch |
| `mr:{N}` | GitLab MR !N's branch |

```console
$ wt switch -                           # Back to previous
$ wt switch ^                           # Default branch worktree
$ wt switch --create fix --base=@       # Branch from current HEAD
$ wt switch --create fix --base=pr:123  # Branch from PR #123's head
$ wt switch pr:123                      # PR #123's branch
$ wt switch mr:101                      # MR !101's branch
```

Shortcuts also apply to `--base`.

## Interactive picker

When called without arguments, `wt switch` opens an interactive picker to browse and select worktrees with live preview. The candidate set widens with `--branches` (local branches without worktrees), `--remotes` (remote branches), and `--prs` (open PRs/MRs — see below).

The CI column shows each row's PR/MR CI and review status, the same as [`wt list --full`](/list/).

<!-- demo: wt-switch-picker.gif 1600x900 | Alt-p to reveal the CI and summary columns as they fill in, then paging a diff, a PR's comment thread, and the PR itself -->
**Keybindings:**

| Key | Action |
|-----|--------|
| `↑`/`↓` | Navigate worktree list |
| (type) | Filter worktrees |
| `Enter` | Switch to selected worktree |
| `Alt-c` | Create new worktree named as entered text |
| `Alt-x` | Remove selected worktree/branch (never forces; not the current worktree) |
| `Alt-y` | Copy selected branch name to the clipboard |
| `Alt-o` | Open the selected row's PR/MR URL in the browser |
| `Alt-r` | Refresh the list (pick up worktrees created elsewhere) |
| `Esc` | Cancel |
| `Alt-1`–`Alt-8` | Jump to a preview tab |
| `Tab`/`Shift-Tab` | Cycle available preview tabs forward/backward |
| `Alt-p` | Toggle preview panel |
| `Ctrl-u`/`Ctrl-d` | Scroll preview up/down |

On macOS, `Alt` is the Option key; the terminal needs to send it as Meta (e.g. Terminal.app's [Use Option as Meta key](https://support.apple.com/guide/terminal/change-profiles-keyboard-settings-trmlkbrd/mac)).

The filter matches each row's branch, path, and — when it has a PR/MR — the PR/MR's number, title, and author. Typing `+` narrows to linked worktrees, and `@` to the current worktree.

**Preview tabs:**

1. **diff** — One net diff from the comparison base through the current worktree: committed, staged, unstaged, and untracked changes
2. **working** — Staged, unstaged, and untracked changes against `HEAD`
3. **committed** — Committed changes since the comparison base
4. **log** — Recent commits; commits already on the default branch have dimmed hashes
5. **remote⇅** — Ahead/behind diff vs upstream tracking branch
6. **summary** — LLM-generated branch summary; requires `[list] summary = true` and [`commit.generation`](/config/#commit)
7. **pr** — The selected row's PR/MR, for any row whose branch has one
8. **comments** — The PR/MR's comment thread, fetched from the forge for any row whose branch has one

The comparison base is the merge-base with the default branch, or with its upstream when the local default branch lags. The picker opens on **diff** for local rows and **pr** for a PR/MR listed by `--prs` but not available locally. A tab with no content for the selected row has a dimmed label, and the active tab's label is underlined. `Tab` and `Shift-Tab` skip the dimmed tabs; `Alt-1` through `Alt-8` open any tab directly. After you choose a tab, that choice stays active while you navigate.

**Pager configuration:** The preview panel pipes diff output through git's pager. Override in user config:

```toml
# ~/.config/worktrunk/config.toml
[switch.picker]
pager = "delta --paging=never --width=$COLUMNS"
```

**Hiding the preview:** Set `preview = false` under `[switch.picker]` to open the picker with the preview hidden; `Alt-p` still shows it.

## Pull requests and merge requests

The `pr:<number>` / `mr:<number>` shortcut and the PR/MR's web URL both resolve to its branch. For same-repo PRs/MRs, worktrunk switches to the branch directly. For fork PRs/MRs, it fetches the ref (`refs/pull/N/head` or `refs/merge-requests/N/head`) and configures `pushRemote` to the fork URL.

A branch left from an earlier switch is fast-forwarded to the PR/MR if no worktree has it checked out and it can fast-forward; otherwise, `wt switch` warns when it is missing commits from the PR/MR.

```console
$ wt switch pr:101                                  # GitHub PR #101
$ wt switch https://github.com/owner/repo/pull/101  # ...the same PR, by URL
$ wt switch mr:101                                  # GitLab MR !101
$ wt switch https://gitlab.com/owner/repo/-/merge_requests/101  # ...the same MR, by URL
$ wt switch --prs                                   # Browse open PRs/MRs in the picker
```

Both work anywhere a branch is accepted, including `--base`. The `--create` flag cannot be used with a PR/MR reference since the branch already exists.

If the PR or MR is on a fork, the local branch uses its branch name directly, so `git push` works normally. If a local branch with that name already exists for a different ref, Worktrunk uses a prefixed branch instead. The prefixed branch can fetch the PR or MR but cannot push to the fork.

The `--prs` flag adds the repository's open PRs (GitHub) or MRs (GitLab) that aren't already in the interactive picker. Selecting one switches to it as `pr:<number>` / `mr:<number>` would.

Requires `gh` (GitHub), `glab` (GitLab), or an equivalent CLI installed and authenticated; see [forge platform](/config/#forge-platform) for Gitea, Azure DevOps, and other supported platforms.

## When wt switch fails

- **Branch doesn't exist** — Use `--create`, or check `wt list --branches`
- **Path occupied** — Another worktree is at the target path; switch to it or remove it
- **Stale directory** — Use `--clobber` to remove a non-worktree directory at the target path

To change which branch a worktree is on, use `git switch` inside that worktree.

## See also

- [`wt list`](/list/) — View all worktrees
- [`wt remove`](/remove/) — Delete worktrees when done
- [`wt merge`](/merge/) — Integrate changes back to the default branch
"#
    )]
    Switch(SwitchArgs),

    /// List worktrees and their status
    #[command(
        after_long_help = r#"Shows uncommitted changes, divergence from the default branch and remote, and optional CI status and LLM summaries.

<!-- demo: wt-list.gif 1600x900 | Progressive rendering, then --full and --branches -->
## Full mode

`--full` adds the [CI status](#ci-status) column, fetched from the forge over the network, and [LLM-generated summaries](#llm-summaries) of each branch's changes.

`--minimal` goes the other way, for a fast listing in repos with many worktrees: it shows only each worktree's branch, path, commit, and custom columns, skipping status, diffs, divergence, URLs, CI, and summaries.

## Examples

List all worktrees:

<!-- wt list -->
```console
$ wt list
  Branch       Status       @±        ^↕        ^…±     Remote⇅  Commit    Age  Message
@ feature-api  +   ↕⇡     +54   -5   ↑4  ↓1  +234  -24   ⇡3      6814f02   30m  Add API tests
^ main             ^⇅                                    ⇡1  ⇣1  41ee083    4d  Merge fix-auth: ha…
+ fix-auth         ↕|                ↑2  ↓1   +25  -11     |     b772e68    5h  Add secure token s…
+ fix-typos        _|                                      |     41ee083    4d  Merge fix-auth: ha…

○ Showing 4 worktrees, 1 with changes, 2 ahead, hidden: Path  (↕ diverged from default)
```

Include CI status, LLM summaries, and branches without worktrees:

<!-- wt list --branches --full -->
```console
$ wt list --branches --full
  Branch       Status       @±        ^↕        ^…±     Summary                       Remote⇅  CI
@ feature-api  +   ↕⇡     +54   -5   ↑4  ↓1  +234  -24  Refactor API to REST archit…   ⇡3      #412
^ main             ^⇅                                                                  ⇡1  ⇣1  #
+ fix-auth         ↕|                ↑2  ↓1   +25  -11  Harden auth with constant-t…     |     #408
+ fix-typos        _|                                                                    |     #410
/ exp             /↕                 ↑2  ↓1  +137       Explore GraphQL schema and…
/ wip             /↕                 ↑1  ↓1   +33       Start API documentation

○ Showing 4 worktrees, 2 branches, 1 with changes, 4 ahead, hidden: Path, Commit, Age, Message
```

Output as JSON for scripting:

```console
$ wt list --format=json
```

## Columns

| Column | Shows |
|--------|-------|
| Branch | Branch name, elided with `…` past 32 characters; a detached worktree shows its short hash |
| Status | Compact symbols (see below) |
| @± | Uncommitted changes, including untracked files: +added -deleted lines |
| ^↕ | Commits ahead/behind default branch |
| ^…± | Lines merging into the default branch would add and delete; the merge-base diff (three-dot) when the merge would conflict |
| Summary | LLM-generated branch summary (see [LLM summaries](#llm-summaries)) |
| Remote⇅ | Commits ahead/behind tracking branch |
| CI | PR/MR number colored by pipeline status; shown with `--full` |
| Path | Worktree directory |
| URL | Dev server URL from project config; dimmed if port is not listening |
| *(custom)* | User-defined [custom columns](#custom-columns) from `[list.custom-columns]` user config [experimental] |
| Commit | Short hash, abbreviated per `core.abbrev` |
| Age | Time since last commit |
| Message | Last commit message (truncated) |

In the headers, `@` stands for the worktree's own `HEAD` and `^` for the default branch, whatever it is named — the same shortcuts `wt switch` accepts.

Counts too large for their column are shortened, rounded down, and drawn brighter: `C` is hundreds and `K` thousands (`↑3C` is 300–399 commits, `+2K` is 2,000–2,999 lines), and `∞` means 10,000 or more. Line counts stay exact up to 999; commit counts up to 99. `--format=json` carries the exact counts.

The table sizes itself to the terminal. When the columns don't all fit, the least important go first — roughly right to left, since the order above runs from identity to nice-to-have — and the summary footer names them (`hidden: Commit, Age, Message`). A wider terminal brings them back. To pin a set rather than leave it to the width, name the columns in [`[list] columns`](/config/#list); a column named there shows even without `--full`. `--format=json` carries every field at any width.

### Gutter

The leftmost column marks each row by physical presence, from most present to least:

| Symbol | Meaning |
|--------|---------|
| `@` | Current worktree |
| `^` | Primary worktree (the repo's home worktree) |
| `+` | Other worktree |
| `/` | Local branch without a worktree (`--branches`) |
| `\|` | Remote branch, not present locally until fetched (`--remotes`) |

### Status symbols

The Status column packs five subcolumns, left to right. Working-tree flags combine (`+!?`); each other subcolumn shows only its highest-priority symbol, top row first, and is blank when nothing applies. [JSON output](#json-output) carries each as independent fields.

When the terminal has room, the footer explains some of the visible symbols, different ones on each run.

#### Working tree

| Symbol | Meaning |
|--------|---------|
| `+` | Staged files |
| `!` | Modified files (unstaged) |
| `?` | Untracked files |

#### Worktree

| Symbol | Meaning |
|--------|---------|
| `✘` | Merge conflicts |
| `↻` | Rebase, merge, cherry-pick, revert, or bisect in progress |
| `⊟` | Prunable (worktree directory or its `.git` gone) |
| `⊞` | Locked |
| `⊘` | Detached HEAD |
| `⚐` | Off the path its branch implies, or the branch is checked out in another worktree too |
| `/` | Branch without a worktree |

#### Default branch

| Symbol | Meaning |
|--------|---------|
| `^` | Primary worktree |
| `∅` | No common ancestor |
| `_` | Same commit, clean — [safe to delete](/remove/#branch-cleanup), row dimmed |
| `⊂` | Content [integrated](/remove/#branch-cleanup) via other history — safe to delete, row dimmed |
| `✗` | Merging would conflict, counting tracked uncommitted changes |
| `–` | Same commit, with uncommitted changes |
| `↕` | Ahead and behind |
| `↑` | Ahead |
| `↓` | Behind |

#### Remote

| Symbol | Meaning |
|--------|---------|
| `\|` | In sync |
| `⇡` | Ahead |
| `⇣` | Behind |
| `⇅` | Ahead and behind |

The last subcolumn holds the branch's marker, set with [`wt config state marker set`](/config/#wt-config-state-marker), usually an emoji. While the table loads, `·` stands in for a value not yet collected, or one that timed out.

### CI status

The CI column shows the branch's open PR/MR — `#3035` on GitHub, Gitea, and Azure DevOps, `!3035` on GitLab — colored by pipeline status, or a bare `#` when no number is available (e.g. branch workflows without a PR/MR). Green, blue, red, yellow, and gray show the pipeline state; magenta and cyan show the review state:

| Indicator | Meaning |
|-----------|---------|
| `#` green | All checks passed |
| `#` blue | Checks in progress |
| `#` red | One or more checks failed |
| `#` yellow | Merge conflicts with the target branch |
| `#` gray | No PR/MR, or no checks configured |
| `⚠` yellow | CI status could not be fetched (expired login, rate limit, network, etc.) |
| `#` magenta | A reviewer requested changes |
| `#` cyan | A review is required (e.g. branch protection) but not yet given |
| (blank) | Branch never pushed, forge CLI not logged in to the host, or no PR/MR and no branch workflow |

A draft PR/MR only dims the cell, and an approved one leaves the color unchanged.

Changes requested (magenta) outranks running checks, while a required review (cyan) only recolors an otherwise green or gray branch. GitLab reports only required reviews and drafts.

CI cells are clickable links to the PR or pipeline page, and appear dimmed for a draft PR/MR or when unpushed local changes make the status stale. Results are cached for 30-60 seconds; use `wt config state cache` to view or clear.

### LLM summaries

Reuses the [`commit.generation`](/config/#commit) command — the same LLM that generates commit messages. Enable with `summary = true` in `[list]` config; requires `--full`. Results are cached until the branch's diff changes.

### Custom columns [experimental]

Each `[list.custom-columns]` entry in user config adds a column. Its key sets the header; its template renders each row's cell. Templates read `{{ vars.* }}`, set with [`wt config state vars set`](/config/#wt-config-state-vars), and `{{ git.branch.* }}`, from `branch.<name>.*` in Git config:

```toml
# ~/.config/worktrunk/config.toml
[list.custom-columns.Ticket]
template = "{{ vars.ticket }}"
```

`wt config --help` covers their templates, widths, and drop priority under [Custom columns](/config/#custom-columns).

---

## JSON output

`--format=json` emits one envelope object. Items carry independent facts; rendered strings (including the collapsed Status value) live under `display`.

How "no value" reads:

- **Absent** — nothing to report: not applicable (`worktree` on a branch-only
  row), not requested this run (the envelope's `collected` records what was),
  or determined-empty (no PR, no lock, not integrated).
- **`null`** — requested but not determined: a task timed out, a check was
  skipped, or a forge fetch failed. This is the JSON form of the table's `·`
  placeholder.

jq treats absent and `null` identically in path expressions, so filters need
no null checks; `has()` distinguishes the two when it matters.

Examples:

```console
# Current worktree path (for scripts)
$ wt list --format=json --minimal | jq -r '.items[] | select(.worktree.current) | .worktree.path'

# Branches with uncommitted changes
$ wt list --format=json | jq '.items[] | select(.worktree.changes.modified)'

# Worktrees with merge conflicts
$ wt list --format=json | jq '.items[] | select(.worktree.changes.conflicted)'

# Branches ahead of main (needs merging)
$ wt list --format=json | jq '.items[] | select(.default_branch.ahead > 0) | .branch'

# Integrated branches (safe to remove)
$ wt list --format=json | jq '.items[] | select(.display.state == "integrated" or .display.state == "empty") | .branch'

# Branches without worktrees
$ wt list --format=json --branches | jq '.items[] | select(.worktree == null) | .branch'

# Worktrees ahead of upstream (needs pushing)
$ wt list --format=json | jq '.items[] | select(.upstream.ahead > 0) | {branch, ahead: .upstream.ahead}'

# Stale CI (local changes not reflected in CI)
$ wt list --format=json --full | jq '.items[] | select(.checks.stale) | .branch'
```

An envelope, trimmed to one item:

```json
{
  "schema": 2,
  "repo": {
    "default_branch": "main",
    "forge": {
      "url": "https://github.com/org/repo",
      "provider": "github",
      "host": "github.com",
      "owner": "org",
      "name": "repo",
      "remote": "origin"
    }
  },
  "collected": {
    "ci": false,
    "summary": false
  },
  "items": [
    {
      "branch": "feature",
      "head": {
        "sha": "05a4a45d…",
        "short_sha": "05a4a45",
        "subject": "Add login page",
        "committed_at": "2025-01-01T08:00:00Z"
      },
      "worktree": {
        "path": "/home/user/repo.feature",
        "modified_at": "2025-01-01T09:30:00Z",
        "main": false,
        "current": true,
        "previous": false,
        "detached": false,
        "branch_mismatch": false,
        "duplicate_branch": false,
        "changes": {
          "staged": false,
          "modified": true,
          "untracked": false,
          "renamed": false,
          "deleted": false,
          "conflicted": false,
          "diff": {
            "added": 10,
            "deleted": 2
          }
        }
      },
      "default_branch": {
        "ahead": 3,
        "behind": 1,
        "diff": {
          "added": 50,
          "deleted": 20
        },
        "orphan": false,
        "merge_conflicts": false
      },
      "upstream": {
        "remote": "origin",
        "branch": "feature",
        "ahead": 0,
        "behind": 2
      },
      "display": {
        "state": "diverged",
        "symbols": "!↕⇣",
        "statusline": "feature …"
      }
    }
  ]
}
```

A JSON Schema for the envelope is published at [worktrunk.dev/schema/list-v2.json](https://worktrunk.dev/schema/list-v2.json).

Envelope fields:

| Field | Type | Description |
|-------|------|-------------|
| `schema` | number | Format version; always `2` |
| `repo` | object | `{default_branch, forge}` — the branch every `default_branch` object measures against (absent when detection failed), and forge metadata derived from the primary remote (absent when no remote URL parses; see [repo object](#repo-object)) |
| `collected` | object | `{ci, summary}` — which gated fact families this run requested, so an absent `pr`/`checks`/`summary` reads as "not requested" rather than "none". Under `--minimal` it also carries `minimal: true`, and items omit `default_branch`, `upstream`, `pr`, `checks`, `dev_server`, `summary`, `marker`, and the worktree's `modified_at`, `operation`, and `changes` |
| `items` | array | One object per row: a worktree, a local branch, or a remote-only branch |

Item fields:

| Field | Type | Description |
|-------|------|-------------|
| `branch` | string/null | Branch name; null for a detached-HEAD worktree. Remote rows carry the bare name with the remote in `remote` |
| `remote` | string | Remote name, present only on remote-only branch rows |
| `head` | object/null | HEAD commit (see [head object](#head-object)); null for unborn branches |
| `worktree` | object | Worktree facts (see [worktree object](#worktree-object)); absent on branch-only rows |
| `default_branch` | object | Relation to the default branch (see [default_branch object](#default-branch-object)); absent on the default branch itself |
| `upstream` | object | Tracking branch (see [upstream object](#upstream-object)); absent when none is configured |
| `pr` | object | Open PR/MR (see [pr object](#pr-object)); collected with `--full` |
| `checks` | object | CI pipeline (see [checks object](#checks-object)); collected with `--full` |
| `dev_server` | object | `{url, listening}` from the project's `list.url` template; absent when not configured |
| `summary` | string | LLM branch summary; needs `--full`, `[list] summary = true`, and a `[commit.generation]` command |
| `marker` | string | Branch marker from [`wt config state marker`](/config/#wt-config-state-marker); absent when none is set |
| `vars` | object | Per-branch variables from [`wt config state vars`](/config/#wt-config-state-vars) |
| `display` | object | Rendered strings (see [display object](#display-object)) |

### head object

| Field | Type | Description |
|-------|------|-------------|
| `sha` | string | Full commit SHA |
| `short_sha` | string/null | Short commit SHA, abbreviated per `core.abbrev` (auto-extends for ambiguous prefixes); null when the commit can't be read |
| `subject` | string/null | Commit subject (first line); null when not loaded, as for a prunable worktree |
| `committed_at` | string/null | Committer time, RFC 3339 UTC; null when not loaded |

### worktree object

Present only on worktree rows. The location attributes are independent, so they co-occur — see [Worktree](#worktree) for the symbols, which pick one:

| Field | Type | Description |
|-------|------|-------------|
| `path` | string | Worktree path |
| `modified_at` | string/null | Later of HEAD committer time and the newest changed or untracked file mtime, RFC 3339 UTC; null when unresolved |
| `main` | boolean | Is the primary worktree: the main worktree, or in a bare repo the one on the default branch |
| `current` | boolean | Is the worktree the command ran from |
| `previous` | boolean | Is the previous worktree (`wt switch -`) |
| `detached` | boolean | HEAD is detached |
| `locked` | object | `{reason}`; absent when not locked |
| `prunable` | object | `{reason}`; absent when git doesn't report the worktree prunable |
| `branch_mismatch` | boolean | Worktree isn't at the path its branch implies |
| `duplicate_branch` | boolean | Another worktree has the same branch checked out |
| `operation` | string/null | In-progress operation: `"merge"`, `"rebase"`, `"cherry_pick"`, `"revert"`, `"bisect"`; absent when none |
| `changes` | object/null | Working-tree state (see [changes object](#changes-object)) |

### changes object

The five change flags map to the [Working tree](#working-tree) symbols (`renamed` and `deleted` have none of their own):

| Field | Type | Description |
|-------|------|-------------|
| `staged` | boolean | Has staged files |
| `modified` | boolean | Has modified files (unstaged) |
| `untracked` | boolean | Has untracked files |
| `renamed` | boolean | Has renamed files |
| `deleted` | boolean | Has deleted files |
| `conflicted` | boolean/null | Tracked files carry merge conflicts |
| `diff` | object/null | Lines changed vs HEAD: `{added, deleted}` |

### default_branch object

Independent facts; the table's priority-collapsed symbol is `display.state`.

| Field | Type | Description |
|-------|------|-------------|
| `ahead` | number/null | Commits ahead of the default branch (null for orphans) |
| `behind` | number/null | Commits behind the default branch (null for orphans) |
| `diff` | object/null | Lines merging into the default branch would change, as in `^…±`: `{added, deleted}` |
| `orphan` | boolean/null | No common ancestor with the default branch |
| `integration` | object/null | `{reason}` — which check found the content [integrated](/remove/#branch-cleanup) (see [integration reasons](#integration-reasons)); absent when determined not-integrated, null when undetermined (a check timed out or was skipped) |
| `merge_conflicts` | boolean/null | Merging into the default branch would conflict, simulated locally with `git merge-tree` |

### upstream object

`ahead` / `behind` drive the [Remote](#remote) divergence symbol:

| Field | Type | Description |
|-------|------|-------------|
| `remote` | string | Remote name (e.g., `"origin"`) |
| `branch` | string/null | Branch name on the remote |
| `ahead` | number | Commits ahead of remote |
| `behind` | number | Commits behind remote |

### pr object

| Field | Type | Description |
|-------|------|-------------|
| `number` | integer/null | PR/MR number |
| `url` | string/null | URL to the PR/MR page |
| `review` | string | Review state (see [review states](#review-states)); absent when the forge reports no review signal |
| `mergeable` | boolean/null | False when the forge reports conflicts, null otherwise |
| `repo` | object | Structured metadata for the repository the PR/MR targets, the upstream for fork PRs (see [repo object](#repo-object)); absent when the URL doesn't parse |

### checks object

| Field | Type | Description |
|-------|------|-------------|
| `status` | string/null | `"passed"`, `"running"`, or `"failed"`; null when a conflicts report masks it |
| `source` | string | `"pr"` (PR/MR) or `"branch"` (branch workflow) |
| `stale` | boolean | Local HEAD differs from remote (unpushed changes) |

Three [CI status](#ci-status) values have no `checks.status` of their own, because the shape of `pr` and `checks` reports them: a fetch error (`⚠`) makes both null, no CI leaves `checks` absent, and merge conflicts leave `checks.status` null with `pr.mergeable` false.

### dev_server object

| Field | Type | Description |
|-------|------|-------------|
| `url` | string | Dev server URL from project config |
| `listening` | boolean/null | Whether the URL's port is listening |

### display object

Presentation only — every value here renders facts that appear elsewhere in the item:

| Field | Type | Description |
|-------|------|-------------|
| `state` | string | The table's collapsed default-branch state (see [state values](#state-values)); absent when none applies |
| `symbols` | string | Raw status symbols without colors (e.g., `"!?↓"`) |
| `statusline` | string | Pre-formatted status with colors and links |
| `columns` | object | Rendered [custom column](#custom-columns) values keyed by header; empty cells omitted |

### repo object

`repo.forge` describes the local checkout's repository as derived from the primary remote. `pr.repo` describes the repository targeted by the PR/MR (for fork PRs, the upstream target).

| Field | Type | Description |
|-------|------|-------------|
| `url` | string | Repository web URL |
| `provider` | string | `"github"`, `"gitlab"`, `"gitea"`, `"azure-devops"`, or `"unknown"` |
| `host` | string | Repository web host |
| `owner` | string | Owner, organization, or namespace path |
| `name` | string | Repository name |
| `project` | string | Azure DevOps project name; absent for other providers |
| `remote` | string | Local remote name; present on `repo.forge`, absent from `pr.repo` |

### state values

`display.state` is the Default branch symbol, as a string:

| Value | Symbol |
|-------|--------|
| `"is_main"` | `^` |
| `"orphan"` | `∅` |
| `"empty"` | `_` |
| `"integrated"` | `⊂` (which check matched is in `default_branch.integration.reason`) |
| `"would_conflict"` | `✗` |
| `"same_commit"` | `–` |
| `"diverged"` | `↕` |
| `"ahead"` | `↑` |
| `"behind"` | `↓` |

### integration reasons

`default_branch.integration.reason` records which check matched. Checks run cheapest-first and the first match wins. See [Default branch](#default-branch) for symbols.

| Value | Meaning |
|-------|---------|
| `"same_commit"` | Branch HEAD is the default branch's commit |
| `"ancestor"` | Branch HEAD is an ancestor of the default branch, which has moved past it |
| `"no_added_changes"` | The three-dot diff (`main...branch`) is empty — no file changes beyond the merge-base |
| `"trees_match"` | Different history, but the branch's tree is identical to the default branch's |
| `"merge_adds_nothing"` | The branch has changes, but merging them leaves the default branch's tree unchanged (e.g. a squash merge where the target advanced on other files) |
| `"patch_id_match"` | The branch's diff matches one default-branch commit (squash), or each branch commit matches a distinct default-branch commit (rebase) |

### review states

`pr.review` is one of `"changes_requested"`, `"pending"`, `"draft"`, `"approved"`, absent when the forge reports no review signal. [CI status](#ci-status) shows how each renders. The vocabulary matches Claude Code's statusline `pr.review_state` field.

`[list] json-schema = 1` selects the retired schema-1 format, a bare array of rows; https://github.com/max-sixty/worktrunk/blob/v0.83.0/docs/src/content/docs/list.md#schema-1 maps its fields to schema 2.

Missing a field that would be generally useful? Open an issue at https://github.com/max-sixty/worktrunk.

## See also

- [`wt switch`](/switch/) — Switch worktrees or open interactive picker
<!-- subdoc: statusline -->"#
    )]
    // TODO: `args_conflicts_with_subcommands` causes confusing errors for unknown
    // subcommands ("cannot be used with --branches") instead of "unknown subcommand".
    // Could fix with external_subcommand + post-parse validation, but not worth the
    // code. The `statusline` subcommand may move elsewhere anyway.
    #[command(args_conflicts_with_subcommands = true)]
    List(ListArgs),

    /// Remove worktree; delete branch if merged
    ///
    /// Defaults to the current worktree.
    #[command(after_long_help = r#"## Examples

Remove current worktree:

<!-- wt remove (docs-example) -->
```console
$ wt remove
◎ Running pre-remove project:cleanup
  flyctl scale count 0
Scaling app to 0 machines
◎ Removing api worktree & branch in background (same commit as main, _)
○ Switched to worktree for main @ ~/repo
```

Remove specific worktrees / branches:

```console
$ wt remove feature-branch
$ wt remove old-feature another-branch
```

To choose interactively, open the [`wt switch` picker](/switch/#interactive-picker) and press `Alt-x` on a row.

Keep the branch:

```console
$ wt remove --no-delete-branch feature-branch
```

If `[remove] delete-branch = false` is configured, use `--delete-branch` to delete a branch for one removal:

```console
$ wt remove --delete-branch feature-branch
```

Force-delete an unmerged branch:

```console
$ wt remove -D experimental
```

## Branch cleanup

By default, branches are deleted when they would add no changes to the default branch if merged. This works with both unchanged git histories, and squash-merge or rebase workflows where commit history differs but file changes match.

Worktrunk checks six conditions:

1. **Same commit** — Branch HEAD equals the default branch. Shows `_` in `wt list`.
2. **Ancestor** — Branch is in target's history (fast-forward or rebase case). Shows `⊂`.
3. **No added changes** — Three-dot diff (`target...branch`) is empty. Shows `⊂`.
4. **Trees match** — Branch tree SHA equals target tree SHA. Shows `⊂`.
5. **Merge adds nothing** — Simulated merge produces the same tree as target. Handles squash-merged branches where target has advanced with changes to different files. Shows `⊂`.
6. **Patch-id match** — Branch's entire diff matches a single squash-merge commit on target, or every commit on the branch matches a distinct commit on target by patch-id (as after a rebase merge or cherry-picks). Fallback for when the simulated merge conflicts because target later modified the same files the branch touched. Shows `⊂`.

The default-branch walk is capped so a single check stays fast; a squash or rebase merge with hundreds of commits landed since the merge point falls outside the cap and needs `-D` to remove.

The 'same commit' check uses the local default branch; for other checks, 'target' means the default branch, or its upstream (e.g., `origin/main`) when strictly ahead.

Branches matching these conditions and with empty working trees are dimmed in `wt list` as safe to delete.

## Force flags

Worktrunk has two force flags for different situations:

| Flag | Scope | When to use |
|------|-------|-------------|
| `--force` (`-f`) | Worktree | Worktree has uncommitted changes |
| `--force-delete` (`-D`) | Branch | Branch has unmerged commits |

```console
$ wt remove feature --force       # Remove dirty worktree
$ wt remove feature -D            # Delete unmerged branch
$ wt remove feature --force -D    # Both
```

Before `--force` discards uncommitted changes, Worktrunk saves them (except ignored files and changes inside submodules) to `refs/wt-backup/<branch>` and prints a command to recover them in a new worktree.

Use `--no-delete-branch` to keep the branch regardless of merge status.

## Background removal

Removal runs in the background by default — the command returns immediately, and output goes to `.git/wt/logs/{branch}/internal/remove.log`. Use `--foreground` to wait for it.

## Reaping processes [experimental]

`--reap` terminates processes left running in the worktree before it is removed — a `post-start` dev server, a file watcher, a language server — freeing the ports and file handles they hold. Processes are discovered by working directory: any process whose current directory is at or under the worktree path (`SIGTERM`, then `SIGKILL` for survivors).

```console
$ wt remove --reap feature
◎ Reaping 2 processes under feature worktree
   ┃ 51234 node
   ┃ 51240 esbuild
✓ Reaped 2 processes
◎ Removing feature worktree & branch in background (same commit as main, _)
```

To avoid killing work the user did not mean to kill, two guards keep `--reap` conservative:

- **Interactive processes are spared.** A process holding a controlling terminal — an interactive shell, or a terminal editor such as `vim` with unsaved buffers — is never reaped, and neither is a process it descends from, such as the tmux server it runs in. The processes `wt` itself descends from are spared too. Only detached processes remain candidates.
- **Discovery is by working directory only.** A process that started in the worktree and later changed directory, or a daemon that reparented to `init`, no longer reports a directory under the worktree and is not found. To reliably reap those, launch them with [`wt step tether`](/step/#wt-step-tether), which kills the whole process group when the worktree is removed.

Unix only; on Windows `--reap` is rejected.

## JSON output

`--format=json` prints a JSON array to stdout, one object per removal: `{kind, branch, path, branch_outcome, branch_checked_out_at}` for a worktree, with `pruned` in place of `path` for a branch-only removal. Branch-only results also include `detached_worktree`: the path of a detached worktree at the branch's expected location, which the removal leaves in place, or `null`.

`branch_outcome` names what happened to the branch, so a caller can tell a deletion the removal declined from one it was never asked to make:

| Value | Meaning |
|-------|---------|
| `deleted` | The branch is gone |
| `deferred` | Left to the background removal, whose result this run doesn't see. `--foreground` never reports it |
| `not_attempted` | No deletion was tried: a detached worktree, a sibling checkout, or `--no-delete-branch` |
| `retained_unmerged` | Declined: the branch was not integrated into the target |
| `retained_checked_out` | Declined: another worktree has the branch checked out |
| `retained_raced` | Declined: the branch moved during the removal. Retry |
| `retained_failed` | The delete command itself failed |

## Hooks

`pre-remove` hooks run before the worktree is deleted (with access to worktree files). `post-remove` hooks run after removal. See [`wt hook`](/hook/) for configuration.

## Detached HEAD worktrees

Detached worktrees have no branch name. Pass the worktree path instead: `wt remove /path/to/worktree`. Removal refuses if the worktree's commits are on no branch or tag and not integrated into the default branch. `--force` removes it after saving them under `refs/wt-backup/`.

## See also

- [`wt merge`](/merge/) — Remove worktree after merging
- [`wt list`](/list/) — View all worktrees
"#)]
    Remove(RemoveArgs),

    /// Merge a branch into the target branch
    ///
    /// Squash & rebase, fast-forward the target branch, remove the worktree.
    #[command(
        after_long_help = r#"Unlike `git merge`, this merges a source branch into the target branch, not the target into the current branch. Similar to clicking "Merge pull request" on GitHub, but locally. The source defaults to the current branch (`--branch` names another); the target defaults to the default branch.

<!-- demo: wt-merge.gif 1600x900 | Creating a worktree, committing in it, and merging it away -->
## Examples

Merge to the default branch:

<!-- wt merge (docs-example) -->
```console
$ wt merge
◎ Running pre-merge project:test
  cargo nextest run
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.02s
     Summary [   0.002s] 2 tests run: 2 passed, 0 skipped
◎ Merging 1 commit to main @ a1b2c3d (no commit/squash/rebase needed)
  * a1b2c3d feat: add hook registration
   hook.rs | 31 +++++++++++++++++++++++++++++++
   1 file changed, 31 insertions(+)
✓ Merged to main (1 commit, 1 file, +31)
◎ Removing hooks worktree & branch in background (same commit as main, _)
○ Switched to worktree for main @ ~/repo
```

Merge to a different branch:

```console
$ wt merge develop
```

Merge another worktree's branch without leaving the current worktree:

```console
$ wt merge --branch feature/auth
$ wt merge develop --branch feature/auth
```

The source branch must have a checked-out worktree. Commit, squash, rebase, and hooks use that worktree and its project configuration. Cleanup removes the source worktree; the invoking worktree stays in place. A rebase conflict is left in the source worktree to resolve or abort.

Keep the worktree after merging:

```console
$ wt merge --no-remove
```

Preserve commit history (no squash):

```console
$ wt merge --no-squash
```

Create a merge commit — rebased semi-linear history by default:

```console
$ wt merge --no-ff
```

Skip committing/squashing (rebase still runs unless --no-rebase):

```console
$ wt merge --no-commit
```

Preserve the exact clean commit graph and tip:

```console
$ wt merge --no-commit --no-rebase
```

## Pipeline

`wt merge` runs these steps:

1. **Commit** — Pre-commit hooks run, then uncommitted changes are committed. Post-commit hooks run in the background if the worktree is kept (see Cleanup). This step is skipped when squashing (the default) — changes are staged during the squash step instead. With `--no-squash`, this is the only commit step.
2. **Squash** — Combines all commits since target into one (like GitHub's "Squash and merge"). Pre-commit hooks see the staged changes, and their edits are staged into the squash commit; post-commit hooks run in the background after committing if the worktree is kept. Use `--stage` to control what gets staged: `all` (default), `tracked`, or `none`. Working-tree changes swept into the squash are backed up first to `refs/wt-backup/<branch>`; see [`wt step squash`](/step/#wt-step-squash) for recovery. With `--no-squash`, individual commits are preserved.
3. **Rebase** — Rebases onto target, skipping when nothing needs replaying ([`wt step rebase`](/step/#wt-step-rebase) gives the conditions). A conflict stops the merge with the rebase left open in the worktree, to resolve or abort. With `--no-rebase`, the graph produced by earlier commit/squash steps is preserved and the target must be able to fast-forward to its tip.
4. **Pre-merge hooks** — Hooks run after rebase, before merge. Failures abort. See [`wt hook`](/hook/).
5. **Merge** — Fast-forward merge to the target branch ([`wt step push`](/step/#wt-step-push)). With `--no-ff`, a merge commit is created instead — semi-linear history after the default rebase, while explicit `--no-rebase` preserves the graph produced by earlier steps before adding the merge commit. Non-fast-forward merges are rejected.
6. **Pre-remove hooks** — Hooks run before removing worktree. Failures abort.
7. **Cleanup** — Removes the worktree and branch. Use `--no-remove` to keep the worktree. When already on the target branch, on the default branch, in the primary worktree, or locked, the worktree is preserved. Removing the worktree skips its post-commit hooks, which would run in it; use pre-remove hooks for work that needs the worktree.
8. **Post-remove + post-merge hooks** — Run in background after cleanup.

Use `--no-commit` to skip committing uncommitted changes and squashing; rebase still runs by default and can rewrite commits unless `--no-rebase` is passed. Combining both flags preserves the exact source graph and requires the target to be its ancestor. Useful after preparing commits manually with `wt step commit`. Requires a clean working tree.

`wt merge` merges into the *local* target branch and never fetches.

## Local CI

Pre-merge hooks run checks locally before merging. A failed check stops the merge:

```toml
# .config/wt.toml
[[pre-merge]]
test = "cargo test"
lint = "cargo clippy"
```

## See also

- [`wt step`](/step/) — Run individual operations (commit, squash, rebase, push)
- [`wt remove`](/remove/) — Remove worktrees without merging
- [`wt switch`](/switch/) — Navigate to other worktrees
"#
    )]
    Merge(MergeArgs),
    /// Deprecated: use `wt switch` instead
    ///
    /// Interactive worktree picker (now integrated into `wt switch`).
    #[command(hide = true)]
    Select {
        /// Include branches without worktrees
        #[arg(long)]
        branches: bool,

        /// Include remote branches
        #[arg(long)]
        remotes: bool,
    },

    /// Run individual operations
    ///
    /// The building blocks of `wt merge` — commit, squash, rebase, push — plus standalone utilities.
    #[command(
        name = "step",
        arg_required_else_help = true,
        after_long_help = r#"## Examples

Commit with LLM-generated message:

<!-- wt step commit (docs-example) -->
```console
$ wt step commit
◎ Generating commit message and committing changes... (2 files, +26)
  feat(validation): add input validation utilities
✓ Committed changes @ a1b2c3d
```

Manual merge workflow with review between steps:

```console
$ wt step commit
$ wt step squash
$ wt step rebase
$ wt step push
```

## Operations

- [`commit`](#wt-step-commit) — Stage and commit with [LLM-generated message](/llm-commits/)
- [`squash`](#wt-step-squash) — Squash all branch commits into one with [LLM-generated message](/llm-commits/)
- [`rebase`](#wt-step-rebase) — Rebase onto target branch
- [`push`](#wt-step-push) — Fast-forward target to current branch
- [`diff`](#wt-step-diff) — Show all changes since branching (committed, staged, unstaged, untracked)
- [`copy-ignored`](#wt-step-copy-ignored) — Copy gitignored files between worktrees
- [`eval`](#wt-step-eval) — Evaluate a template expression
- [`for-each`](#wt-step-for-each) — Run a command in every worktree
- [`promote`](#wt-step-promote) — [experimental] Swap a branch into the main worktree
- [`prune`](#wt-step-prune) — Remove worktrees and branches merged into the default branch
- [`relocate`](#wt-step-relocate) — [experimental] Move worktrees to expected paths
- [`tether`](#wt-step-tether) — [experimental] Run a command; kill its whole process tree when its worktree is removed
- [`<alias>`](/extending/#aliases) — Run a configured command alias

## See also

- [`wt merge`](/merge/) — Runs commit → squash → rebase → hooks → push → cleanup automatically
- [`wt hook`](/hook/) — Run configured hooks
- [Aliases](/extending/#aliases) — Custom command templates run as `wt <name>`
<!-- subdoc: commit -->
<!-- subdoc: squash -->
<!-- subdoc: rebase -->
<!-- subdoc: push -->
<!-- subdoc: diff -->
<!-- subdoc: copy-ignored -->
<!-- subdoc: eval -->
<!-- subdoc: for-each -->
<!-- subdoc: promote -->
<!-- subdoc: prune -->
<!-- subdoc: relocate -->
<!-- subdoc: tether -->"#
    )]
    Step {
        #[command(subcommand)]
        action: StepCommand,
    },

    /// Run configured hooks
    #[command(
        name = "hook",
        after_long_help = r#"Hooks are shell commands that run at key points in the worktree lifecycle — automatically during `wt switch`, `wt merge`, & `wt remove`, or on demand via `wt hook <type>`. Both user and project hooks are supported.

# Hook Types

| Event | `pre-` — blocking | `post-` — background |
|-------|-------------------|---------------------|
| **switch** | `pre-switch` | `post-switch` |
| **create** | `pre-start` | `post-start` |
| **commit** | `pre-commit` | `post-commit` |
| **merge** | `pre-merge` | `post-merge` |
| **remove** | `pre-remove` | `post-remove` |

`pre-*` hooks block — failure aborts the operation. `post-*` hooks run in the background with output logged (use [`wt config state logs`](/config/#wt-config-state-logs) to find and manage log files); a failed background hook warns with its log path on the next `wt list`, `wt switch`, `wt merge`, `wt remove` or `wt hook` run. `wt hook <type> --foreground` runs one inline instead, so its output arrives in the terminal. Use `-v` to see the template variables for background hooks; `wt hook <type> --dry-run` previews the commands.

The most common creation hook is `post-start` — it runs background tasks (dev servers, file copying, builds) without blocking worktree creation. Prefer `post-start` over `pre-start` unless a later step needs the work completed first.

| Hook | Purpose |
|------|---------|
| `pre-switch` | Runs in the source worktree before switching — creating, switching to existing, or staying on current |
| `post-switch` | Triggers on all switch results: creating, switching to existing, or staying on current |
| `pre-start` | Runs once when a new worktree is created, blocking `post-start`/`--execute` until complete: dependency install, env file generation |
| `post-start` | Runs once when a new worktree is created, in the background: dev servers, long builds, file watchers, copying caches |
| `pre-commit` | Formatters, linters, type checking — runs before any Worktrunk commit (`wt step commit`, `wt step squash`, and the commit `wt merge` makes) |
| `post-commit` | CI triggers, notifications, background linting |
| `pre-merge` | Tests, security scans, build verification — runs after rebase, before merge to target |
| `post-merge` | Deployment, notifications, installing updated binaries. Runs in the target branch worktree if it exists, otherwise the primary worktree |
| `pre-remove` | Cleanup before worktree deletion: saving test artifacts, backing up state. Runs in the worktree being removed |
| `post-remove` | Stopping dev servers, removing containers, notifying external systems. Template variables reference the removed worktree |

During `wt merge`, the blocking hooks run in this order: pre-commit → pre-merge → pre-remove. The `post-*` hooks start together once the merge finishes, except `post-commit`, which is skipped when the merge removes the worktree it would run in. See [`wt merge`](/merge/#pipeline) for the complete pipeline.

# Security

Project commands require approval on first run:

```
▲ repo needs approval to execute 3 commands:

○ pre-start install:
   npm ci
○ pre-start build:
   cargo build --release
○ pre-start env:
   echo 'PORT={{ branch | hash_port }}' > .env.local

❯ Allow and remember? [y/N]
```

- Approvals are saved to `~/.config/worktrunk/approvals.toml`
- If a command changes, new approval is required
- Declining skips every hook for that operation — user hooks and already-approved project commands included — and continues without them; saved approvals are unaffected
- Use `--yes` to bypass prompts — useful for CI and automation
- Use `--no-hooks` to skip hooks — accepted by the commands that run them (`wt switch`, `wt merge`, `wt remove`, `wt step commit`, `wt step squash`, `wt step prune`), not by `wt hook`

Manage approvals with `wt config approvals add` and `wt config approvals clear`.

# Configuration

Hooks can be defined in project config (`.config/wt.toml`) or user config (`~/.config/worktrunk/config.toml`). Both use the same format. The project config is read from the worktree the command ran in.

## Hook forms

Hooks take one of three forms, determined by their TOML shape.

A string is a single command:

```toml
# .config/wt.toml
pre-start = "npm install"
```

A table names commands. With multiple keys, they run concurrently:

```toml
# .config/wt.toml
[post-start]
server = "npm run dev"
watch = "npm run watch"
```

A pipeline is a sequence of `[[hook]]` blocks run in order. Each block is one step; multiple keys within a block run concurrently. A failing step aborts the rest of the pipeline:

```toml
# .config/wt.toml
[[post-start]]
install = "npm ci"

[[post-start]]
build = "npm run build"
server = "npm run dev"
```

Here `install` runs first, then `build` and `server` run together.

Templates are checked before the pipeline starts. One that can't parse, or that fails to expand from values no earlier step can change, such as an unguarded `{{ branch }}` in a detached worktree, stops the hook before any step from either source runs, and the command exits nonzero. Templates render as each step runs, so a step can store [per-branch vars](/config/#wt-config-state-vars) that later steps read via `{{ vars.<key> }}`. Previews (`wt hook <type> --dry-run`, `wt hook show --expanded`) leave `{{ vars.* }}` references unexpanded for that reason.

Most hooks don't need `[[hook]]` blocks. Reach for them when there's a dependency chain — typically setup that must complete before later steps, like installing dependencies before running a build and dev server concurrently.

## Project vs user hooks

| Aspect | Project hooks | User hooks |
|--------|--------------|------------|
| Location | `.config/wt.toml` | `~/.config/worktrunk/config.toml` |
| Scope | Single repository | All repositories (or [per-project](/config/#user-project-specific-settings)) |
| Approval | Required | Not required |
| Execution order | `pre-*`: after user hooks. `post-*`: alongside them | `pre-*`: first. `post-*`: alongside project hooks |

To run a specific hook when user and project both define the same name, use `user:name` or `project:name` syntax.

For `pre-*` hooks, a user-hook failure skips project hooks. For `post-*` hooks, a step failing in one source does not stop the other. Concurrent hooks can race when writing the same file or running Git in the same worktree. Commands that depend on each other should use ordered `[[hook]]` blocks within one source.

## Template variables

Hooks can use template variables that expand at runtime:

| Kind | Variable | Description |
|------|----------|-------------|
| active    | `{{ branch }}`                | Branch name; unset in a detached worktree |
|           | `{{ worktree_path }}`         | Worktree path |
|           | `{{ worktree_name }}`         | Worktree directory name |
|           | `{{ commit }}`                | Branch HEAD SHA |
|           | `{{ short_commit }}`          | Branch HEAD SHA, abbreviated per `core.abbrev` |
|           | `{{ upstream }}`              | Branch upstream (if tracking a remote) |
| operation | `{{ base }}`                  | Base branch name (switch/create only) |
|           | `{{ base_worktree_path }}`    | Base worktree path |
|           | `{{ target }}`                | Target branch name |
|           | `{{ target_worktree_path }}`  | Target worktree path (when target has a worktree) |
|           | `{{ pr_number }}`             | PR/MR number (switch and create hooks; when switching via `pr:N` / `mr:N`) |
|           | `{{ pr_url }}`                | PR/MR web URL (switch and create hooks; when switching via `pr:N` / `mr:N`) |
| repo      | `{{ repo }}`                  | Repository directory name |
|           | `{{ repo_path }}`             | Absolute path to repository root |
|           | `{{ owner }}`                 | Primary remote owner path (may include subgroups) |
|           | `{{ remote_repo }}`           | Repository name from the primary remote URL, without `.git` |
|           | `{{ primary_worktree_path }}` | Primary worktree path |
|           | `{{ default_branch }}`        | Default branch name |
|           | `{{ remote }}`                | Primary remote name |
|           | `{{ remote_url }}`            | Remote URL |
| exec      | `{{ cwd }}`                   | Directory where the hook command runs |
|           | `{{ hook_type }}`             | Hook type being run (e.g. `pre-start`, `pre-merge`) |
|           | `{{ hook_name }}`             | Hook command name (if named) |
|           | `{{ args }}`                  | Tokens forwarded from the CLI — see [Running Hooks Manually](#running-hooks-manually) |
| user      | `{{ vars.<key> }}`            | Per-branch variables from [`wt config state vars`](/config/#wt-config-state-vars) |

The `repo` variables (`repo`, `repo_path`, `owner`, `remote_repo`, `primary_worktree_path`, `default_branch`, `remote`, `remote_url`) are constant across the whole repository — `default_branch` is the same in every worktree. The `active` variables (`branch`, `worktree_path`, `worktree_name`, `commit`, `short_commit`, `upstream`) vary per worktree.

Bare variables (`branch`, `worktree_path`, `commit`) refer to the branch the operation acts on: the destination for switch/create, the source for merge/remove. `base` and `target` give the other side:

| Operation | Bare vars | `base` | `target` |
|-----------|-----------|--------|----------|
| switch/create | destination | where you came from | = bare vars |
| commit (during merge/squash) | worktree being squashed | unset | integration target |
| merge | feature being merged | unset | merge target |
| remove | branch being removed | unset | where you end up |

All hooks share the same perspective — `{{ branch | hash_port }}` produces the same port in `post-start` and `post-remove`.

`cwd` is the worktree root where the hook command runs. It equals `worktree_path` except in three cases:

- `pre-switch`: hook runs in the source worktree; `worktree_path` is the destination, or the source when the switch creates a new worktree (use `pre-start` to work in the new worktree)
- `post-remove`: the active worktree is gone, so the hook runs in the primary worktree (during `wt merge`, the target branch's worktree if it has one)
- `post-merge`: the hook runs in the target branch's worktree (the primary worktree if the target has none)

Undefined variables error — use conditionals or defaults for optional behavior:

```toml
# .config/wt.toml
[pre-start]
# Rebase onto upstream if tracking a remote branch (e.g., wt switch --create feature --base origin/feature)
sync = "{% if upstream %}git fetch && git rebase {{ upstream }}{% endif %}"
```

A detached worktree has no branch, so `branch` — and a `base` or `target` that names that worktree — is undefined there; guard with `{% if branch %}`. A command that identifies the worktree rather than its branch can use `worktree_name` or `worktree_path`, which every worktree has.

Run any hook-firing command with `-v` to see the resolved variables for the actual invocation — each hook prints a `template variables:` block showing every in-scope variable and its value (`(unset)` for conditional vars that didn't populate, like `target_worktree_path` during `wt switch -`). Aliases do the same under `-v`: `wt -v <alias>` prints the alias's in-scope variables before the pipeline runs.

Variables use dot access and the `default` filter for missing keys. JSON object/array values are parsed automatically, so `{{ vars.config.port }}` works when the value is `{"port": 3000}`. Reading a key of a variable that is itself unset is an error, so give the variable a default too:

```toml
# .config/wt.toml
[post-start]
dev = "ENV={{ vars.env | default('development') }} npm start -- --port {{ (vars.config | default({})).port | default('3000') }}"
```

The `tojson` filter renders a whole object or array as JSON, for commands that take JSON input:

```toml
# .config/wt.toml
[post-start]
seed = "curl -X POST localhost:3000/seed -d {{ vars.config | tojson }}"
```

Logic that templates can't express belongs in a script, with the values it needs passed as arguments:

```toml
# .config/wt.toml
[post-start]
setup = "python3 scripts/post-start-setup.py {{ branch }} {{ repo }}"
```

```python
# scripts/post-start-setup.py
import subprocess, sys
branch, repo = sys.argv[1], sys.argv[2]
if branch.startswith('feature/') and 'backend' in repo:
    subprocess.run(['make', 'seed-db'])
```

## Worktrunk filters

Templates support Jinja2 filters for transforming values:

| Filter | Example | Description |
|--------|---------|-------------|
| `sanitize` | `{{ branch \| sanitize }}` | Replace `/` and `\` with `-` |
| `sanitize_db` | `{{ branch \| sanitize_db }}` | Database-safe identifier with hash suffix (`[a-z0-9_]`, max 48 chars) |
| `sanitize_hash` | `{{ branch \| sanitize_hash }}` | Filesystem-safe name with hash suffix for uniqueness |
| `hash` | `{{ branch \| hash }}` | 3-character base36 digest of the input |
| `hash_port` | `{{ branch \| hash_port }}` | Hash to port 10000-19999 |
| `dirname` | `{{ repo_path \| dirname }}` | Strip the last path component (`/a/b/c` → `/a/b`) |
| `basename` | `{{ repo_path \| basename }}` | Keep only the last path component (`/a/b/c` → `c`) |
| `codename(n)` | `{{ branch \| codename(2) }}` | Deterministic friendly words |

The `sanitize_db` filter produces database-safe identifiers — lowercase alphanumeric and underscores, no leading digits, with a 3-character hash suffix to avoid collisions and reserved words. The `sanitize_hash` filter produces a filesystem-safe name and appends a 3-character hash suffix when sanitization changed the input, so distinct originals never collide — already-safe names pass through unchanged. The `codename(n)` filter produces deterministic friendly names from an input string: `codename(1)` returns a noun, `codename(2)` returns `adjective-noun`, and higher counts add more adjectives. The pool is large (~1.26M combinations for `codename(2)`), so it usually stands alone as a worktree leaf — the [`worktree-path` recipes](/config/#worktree-path-template) show it both alone and under a branch-named parent directory.

The `hash` filter is the bare 3-character base36 digest, useful for composing your own truncate-with-collision-avoidance recipes when an output budget is tight (e.g., Unix socket paths capped at 107 bytes):

```toml
# ~/.config/worktrunk/config.toml
# Truncated branch slug + hash: collisions remain disambiguated even when prefixes match
worktree-path = "/tmp/{{ (branch | sanitize)[:20] }}_{{ branch | sanitize | hash }}"
```

The `dirname` and `basename` filters traverse paths. They're useful for bare repos in a hidden directory like `myproject/.git`, where `{{ repo }}` resolves to `.git`:

```toml
# ~/.config/worktrunk/config.toml
# Place worktrees as siblings of the bare repo, named `<wrapper>.<branch>`
worktree-path = "{{ repo_path }}/../{{ repo_path | dirname | basename }}.{{ branch | sanitize }}"
```

The `hash_port` filter is useful for running dev servers on unique ports per worktree:

```toml
# .config/wt.toml
[post-start]
dev = "npm run dev -- --host {{ branch }}.localhost --port {{ branch | hash_port }}"
```

Hash any string, including concatenations:

```toml
# .config/wt.toml
# Unique port per repo+branch combination
[post-start]
dev = "npm run dev -- --port {{ (repo ~ '-' ~ branch) | hash_port }}"
```

Variables are shell-escaped automatically — quotes around `{{ ... }}` are unnecessary and can cause issues with special characters.

## Worktrunk functions

Templates also support functions for dynamic lookups:

| Function | Example | Description |
|----------|---------|-------------|
| `worktree_path_of_branch(branch)` | `{{ worktree_path_of_branch("main") }}` | Look up the path of a branch's worktree |
| `expected_worktree_path_of_branch(branch)` | `{{ expected_worktree_path_of_branch("feature") }}` | Where `wt switch` expects the branch's worktree |

The `worktree_path_of_branch` function returns the filesystem path of a worktree given a branch name, or an empty string if no worktree exists for that branch. This is useful for referencing files in other worktrees:

```toml
# .config/wt.toml
[pre-start]
# Copy config from main worktree
setup = "cp {{ worktree_path_of_branch('main') }}/config.local {{ worktree_path }}"
```

The `expected_worktree_path_of_branch` function returns the path `wt switch --create` would use for a branch, whether or not a worktree exists there. Unlike `worktree_path_of_branch`, it still returns that path after the worktree there has moved to another branch. For example, this switches to the worktree at `feature`'s path, whichever branch it now holds:

```bash
wt switch "$(wt step eval "{{ expected_worktree_path_of_branch('feature') }}")"
```

## Interactive hooks

A hook command inherits wt's stdin, so it can prompt, when it runs in the foreground on its own. These get empty stdin instead: the keys of a multi-key table, every command of a `wt hook <type> --foreground` run that selects both the user's and the project's `post-*` hooks, `post-*` hooks running in the background, and the hooks `wt step prune` runs for several worktrees at once. This `pre-start` hook asks before trusting the worktree:

```toml
# .config/wt.toml
[pre-start]
trust = "gum confirm 'trust this worktree?' && mise trust"
```

## Copying untracked files

Git worktrees share the repository but not untracked files. [`wt step copy-ignored`](/step/#wt-step-copy-ignored) copies gitignored files between worktrees:

```toml
# .config/wt.toml
[post-start]
copy = "wt step copy-ignored"
```

# Running Hooks Manually

`wt hook <type>` runs hooks on demand — useful for testing during development, running in CI pipelines, or re-running after a failure.

```console
$ wt hook pre-merge              # Run all pre-merge hooks
$ wt hook pre-merge test         # Run hooks named "test" from both sources
$ wt hook pre-merge test build   # Run hooks named "test" and "build"
$ wt hook pre-merge user:        # Run all user hooks
$ wt hook pre-merge project:     # Run all project hooks
$ wt hook pre-merge user:test    # Run only user's "test" hook
$ wt hook pre-merge --yes        # Skip approval prompts (for CI)
$ wt hook pre-start --branch=feature/test    # Override a template variable
$ wt hook pre-merge -- --extra args     # Forward tokens into {{ args }}
```

The `user:` and `project:` prefixes filter by source. Use `user:` or `project:` alone to run all hooks from that source, or `user:name` / `project:name` to run a specific hook. A name that matches no configured hook is an error, and nothing runs, even if other filters match; a bare `user:` or `project:` with no hooks only warns, so use it for hooks that may be absent.

<!-- wt hook pre-merge (docs-example) -->
```console
$ wt hook pre-merge
◎ Running pre-merge project:test
  cargo test
    Finished test [unoptimized + debuginfo] target(s) in 0.12s
     Running unittests src/lib.rs (target/debug/deps/worktrunk-abc123)

running 18 tests
test auth::tests::test_jwt_decode ... ok
test auth::tests::test_jwt_encode ... ok
test auth::tests::test_token_refresh ... ok
test auth::tests::test_token_validation ... ok

test result: ok. 18 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.08s
◎ Running pre-merge project:lint
  cargo clippy
    Checking worktrunk v0.1.0
    Finished dev [unoptimized + debuginfo] target(s) in 1.23s
```

```console
$ wt hook post-start
◎ Running post-start: project @ ~/acme
```

## Passing values

`--KEY=VALUE` binds `KEY` whenever `{{ KEY }}` appears in any selected hook command — the same smart-routing rule `wt <alias>` uses. Built-in variables can be overridden: `--branch=foo` sets `{{ branch }}` inside hook templates (the worktree's actual branch doesn't move). Hyphens in keys become underscores: `--my-var=x` sets `{{ my_var }}`.

Any `--KEY=VALUE` whose key isn't referenced by a selected hook template forwards into `{{ args }}` as a literal `--KEY=VALUE` token. Tokens after `--` also forward into `{{ args }}` verbatim. `{{ args }}` renders as a space-joined, shell-escaped string; index with `{{ args[0] }}`, loop with `{% for a in args %}…{% endfor %}`, count with `{{ args | length }}`.

# Recipes

- [Eliminate cold starts](/tips-patterns/#eliminate-cold-starts): `wt step copy-ignored` in `post-start` shares build caches and dependencies; use a `[[post-start]]` pipeline when a later hook depends on the copy
- [Dev server per worktree](/tips-patterns/#dev-server-per-worktree): `wt step tether` in `post-start` runs the dev server and kills its whole process group when the worktree is removed, with optional subdomain routing
- [Database per worktree](/tips-patterns/#database-per-worktree): a `post-start` pipeline stores container name, port, and connection string as [per-branch vars](/config/#wt-config-state-vars) that later hooks reference
- [Progressive validation](/tips-patterns/#progressive-validation): quick lint/typecheck in `pre-commit`, expensive tests and builds in `pre-merge`
- [Target-specific hooks](/tips-patterns/#target-specific-hooks): branch on `{{ target }}` in `post-merge` for per-environment deploys

## See also

- [`wt merge`](/merge/) — Runs hooks automatically during merge
- [`wt switch`](/switch/) — Runs pre-start/post-start hooks on `--create`
- [`wt config approvals`](/config/#wt-config-approvals) — Manage approvals
- [`wt config state logs`](/config/#wt-config-state-logs) — Access background hook logs
"#
    )]
    Hook {
        #[command(subcommand)]
        action: HookCommand,
    },

    /// Manage user & project configs
    ///
    /// Includes shell integration, hooks, and saved state.
    #[command(after_long_help = r#"## Examples

Install shell integration (required for directory switching):

```console
$ wt config shell install
```

Create user config file with documented examples:

```console
$ wt config create
```

Create project config file (`.config/wt.toml`) for hooks:

```console
$ wt config create --project
```

Show current configuration and file locations:

```console
$ wt config show
```

## Configuration files

| File | Location | Contains | Committed & shared |
|------|----------|----------|--------------------|
| **User config** | `~/.config/worktrunk/config.toml` | Worktree path template, LLM commit configs, etc | ✗ |
| **Project config** | `.config/wt.toml` | Project hooks, dev server URL | ✓ |

Organizations can deploy a system-wide config file for shared defaults — run `wt config show` for the platform-specific location.

**User config** — personal preferences:

```toml
# ~/.config/worktrunk/config.toml
worktree-path = ".worktrees/{{ branch | sanitize }}"

[commit.generation]
command = "MAX_THINKING_TOKENS=0 claude -p --no-session-persistence --model=haiku --tools='' --safe-mode --setting-sources='user' --system-prompt=''"
```

**Project config** — shared team settings:

```toml
# .config/wt.toml
[pre-start]
deps = "npm ci"

[pre-merge]
test = "npm test"
```

<!-- USER_CONFIG_START -->
# User Configuration

Create with `wt config create`. Values shown are defaults unless noted otherwise.

Location:

- macOS/Linux: `~/.config/worktrunk/config.toml` (or `$XDG_CONFIG_HOME` if set)
- Windows: `%APPDATA%\worktrunk\config.toml`

## Worktree path template

Controls where new worktrees are created.

**Available template variables:**

- `{{ repo_path }}` — absolute path to the repository root (e.g., `/Users/me/code/myproject`. Or for bare repos, the bare directory itself)
- `{{ repo }}` — repository directory name (e.g., `myproject`)
- `{{ owner }}` — primary remote owner path (may include subgroups like `group/subgroup`)
- `{{ remote_repo }}` — repository name in the primary remote URL, without `.git` (e.g., `myproject`); differs from `{{ repo }}`, the directory on disk, when a clone was renamed
- `{{ branch }}` — raw branch name (e.g., `feature/auth`)
- `{{ branch | sanitize }}` — filesystem-safe: `/` and `\` become `-` (e.g., `feature-auth`)
- `{{ branch | sanitize_db }}` — database-safe: lowercase, underscores, hash suffix (e.g., `feature_auth_x7k`)
- `{{ branch | codename(2) }}` — deterministic friendly name from a ~1.26M-combo pool (e.g., `malleable-opah`)

This is a smaller set than [the variables hooks and aliases get](/hook/#template-variables).

**Examples** for repo at `~/code/myproject`, branch `feature/auth`:

Default — sibling directory (`~/code/myproject.feature-auth`):

```toml
worktree-path = "{{ repo_path }}/../{{ repo }}.{{ branch | sanitize }}"
```

Inside the repository (`~/code/myproject/.worktrees/feature-auth`; add `.worktrees/` to `.gitignore` or `.git/info/exclude`):

```toml
worktree-path = "{{ repo_path }}/.worktrees/{{ branch | sanitize }}"
```

Friendly branch-derived names (`~/code/myproject.malleable-opah`):

```toml
worktree-path = "{{ repo_path }}/../{{ repo }}.{{ branch | codename(2) }}"
```

Friendly names with branch identity in a parent directory (`~/code/worktrees/feature-auth/malleable-opah`):

```toml
worktree-path = "{{ repo_path }}/../worktrees/{{ branch | sanitize }}/{{ branch | codename(2) }}"
```

Centralized worktrees directory (`~/worktrees/myproject/feature-auth`):

```toml
worktree-path = "~/worktrees/{{ repo }}/{{ branch | sanitize }}"
```

By remote owner path (`~/development/max-sixty/myproject/feature/auth`):

```toml
worktree-path = "~/development/{{ owner }}/{{ repo }}/{{ branch }}"
```

Bare repository cloned to `~/code/myproject/.git` (`~/code/myproject/feature-auth`):

```toml
worktree-path = "{{ repo_path }}/../{{ branch | sanitize }}"
```

`~` expands to the home directory. Relative paths resolve from `repo_path`.

## Private project config

`project-config` names a [project config](/config/#project-configuration) file kept outside the repository, for settings you don't commit there. It takes the template variables above except `{{ branch }}`, so one line covers every repository, and all worktrees of a repository read the same file. Unset by default.

```toml
project-config = "~/private/wt/{{ owner }}/{{ remote_repo }}.toml"
```

When the file exists, it replaces the repository's `.config/wt.toml`; the two are not merged. Otherwise `.config/wt.toml` applies. A repository without a remote has no `{{ owner }}` or `{{ remote_repo }}`, so a template using them names no file there unless it supplies defaults, as in `{{ owner | default('local') }}/{{ remote_repo | default(repo) }}`. Its hooks need approval like any project hooks.

To keep the file inside each clone, where git doesn't track it:

```toml
project-config = "{{ repo_path }}/.git/wt.toml"
```

## LLM commit messages

Generate commit messages automatically during merge. Requires an external CLI tool.

### Claude Code

```toml
[commit.generation]
command = "MAX_THINKING_TOKENS=0 claude -p --no-session-persistence --model=haiku --tools='' --safe-mode --setting-sources='user' --system-prompt=''"
```

### Codex

Create `~/.codex/worktrunk-commit-instructions.txt` containing just `.` (no newline). Accepting Worktrunk's first-run Codex setup creates the file for you.

```toml
[commit.generation]
command = "codex exec -m gpt-6-luna -c model_reasoning_effort='none' -c project_doc_max_bytes=0 -c skills.max_context_tokens=1 -c agents.enabled=false -c features.goals=false -c web_search=disabled -c 'model_instructions_file=\"~/.codex/worktrunk-commit-instructions.txt\"' -c features.shell_tool=false -c features.unified_exec=false -c features.apps=false -c features.plugins=false --ephemeral --sandbox=read-only --json - | jq -sr '[.[] | select(.item.type? == \"agent_message\")] | last.item.text'"
```

### OpenCode

```toml
[commit.generation]
command = "opencode run -m anthropic/claude-haiku-5-5 --variant fast"
```

### Pi

```toml
[commit.generation]
command = "pi -p --no-session --no-tools --no-extensions --no-skills --no-prompt-templates --no-context-files --model anthropic/claude-haiku-5-5 --thinking off"
```

See [LLM commits docs](/llm-commits/) for setup and [Custom prompt templates](#custom-prompt-templates) for template customization.

## Command config

### List

Persistent flag values for `wt list`. Override on command line as needed.

```toml
[list]
summary = false    # Enable LLM branch summaries (requires [commit.generation])

full = false       # Show CI status and LLM summaries (--full)
branches = false   # Include branches without worktrees (--branches)
remotes = false    # Include remote-only branches (--remotes)

json-schema = 2    # JSON output schema: 2 (envelope, default) or 1 (bare array)

columns = ["branch", "status", "ci", "path"]   # Columns to show, in order — built-ins or custom headers (omit for the default set)

timeout-ms = 0     # Wall-clock budget for the entire collect phase; 0 disables
```

`columns` selects and orders the columns the `wt list` table and the `wt switch`
picker render; `--format json` ignores it. Omit it
for the default set. It is meant to drive a per-invocation
[alias](/extending/#aliases) (`wt --config-set 'list.columns=[…]' list`),
giving a named view without disturbing the default `wt list`. A static setting
works but pins one layout over a table that otherwise adapts to `--full` and
terminal width.

Valid built-in names:

- `branch` — The branch name
- `status` — Git status symbols, plus any user-defined status
- `working-diff` — Uncommitted line changes against `HEAD`, including untracked files (header `@±`)
- `ahead-behind` — Commits ahead of and behind the default branch (header `^↕`)
- `branch-diff` — Lines merging into the default branch would add and delete (header `^…±`)
- `summary` — An LLM-generated summary of the branch
- `upstream` — Commits ahead of and behind the upstream tracking branch (header `Remote⇅`)
- `ci` — CI status of the head commit
- `path` — The worktree's path
- `url` — Dev-server URL from the `[list] url` template
- `commit` — The head commit's short hash
- `age` — Time since the last commit
- `message` — The head commit's subject

A selection mixes built-ins with [custom columns](#custom-columns), each named
by its `[list.custom-columns]` header (`columns = ["branch", "Ticket", "ci"]`),
and is exhaustive: only the listed columns render. Omit `columns` to keep the
default set, where custom columns append automatically.

Listing a column forces it on, space permitting: `ci` shows without `--full`. A
column whose data source is missing still stays hidden — `summary` needs an LLM
command (`[commit.generation]`), `url` needs a `[list] url` template.

#### Custom columns [experimental]

Custom columns add per-branch context to the `wt list` table. Each
`[list.custom-columns]` entry is a column: the key is the header, the template
renders each row's cell.

```toml
[list.custom-columns.Ticket]
template = "{{ vars.ticket }}"   # Required; the result is the cell text
width = 20                       # Optional max display width (default: 40)
priority = 9                     # Optional drop order when the terminal narrows;
                                 # lower = kept longer (default: 9, the URL band)
```

Templates share the same context as `[list] url`: active-branch and repository
variables (`{{ branch }}`, `{{ worktree_path }}`, `{{ worktree_name }}`,
`{{ commit }}`, `{{ short_commit }}`, `{{ upstream }}`, `{{ repo }}`,
`{{ repo_path }}`, `{{ owner }}`, `{{ remote_repo }}`,
`{{ primary_worktree_path }}`, `{{ default_branch }}`, `{{ remote }}`,
`{{ remote_url }}`; `worktree_path` and `worktree_name` are empty for
branch-only rows) plus two per-branch namespaces:

- `{{ vars.* }}` — values stored with
  [`wt config state vars set`](/config/#wt-config-state-vars).
- `{{ git.branch.* }}` — the branch's own git config under `branch.<name>.*`,
  read straight from `git config` (e.g. `{{ git.branch.jira }}` for a key you
  set yourself, or the git-native `description`). Git lowercases config variable
  names, so `branch.<name>.nvciShelf` reads as `{{ git.branch.nvcishelf }}`.

All standard filters work (`sanitize`, `hash_port`, `codename`, …). A row
where the template renders empty (e.g. a branch without the key) shows an
empty cell; a column that is empty for every row is dropped from the table.
`wt list --format json` includes the rendered values under
`items[].display.columns`.

A `Jira` column reading a key kept in git config, and a `Summary` column
showing just the first line of the git-native branch description:

```toml
[list.custom-columns.Jira]
template = "{{ git.branch.jira }}"

[list.custom-columns.Summary]
template = "{{ git.branch.description | lines | first }}"
```

### Commit

Shared by `wt step commit`, `wt step squash`, and `wt merge`.

```toml
[commit]
stage = "all"      # What to stage before commit: "all", "tracked", or "none"
```

### Merge

Most flags are on by default. Set to false to change default behavior.

```toml
[merge]
squash = true      # Squash commits into one (--no-squash to preserve history)
commit = true      # Commit uncommitted changes first (--no-commit to skip)
rebase = true      # Rebase onto target before merge (--no-rebase to skip)
remove = true      # Remove worktree after merge (--no-remove to keep)
verify = true      # Run hooks (--no-hooks to skip)
ff = true          # Fast-forward merge (--no-ff to create a merge commit instead)
```

### Remove

Persistent flag values for `wt remove` and `wt step prune`. Override on command line as needed.

```toml
[remove]
delete-branch = true   # Delete branch after removal (--no-delete-branch to keep)
```

### Switch

```toml
[switch]
cd = true          # Change directory after switching (--no-cd to skip)

[switch.picker]
pager = "delta --paging=never"   # Example: override git's core.pager for diff preview
preview = true                   # Show the preview panel on open (Alt-p toggles)
```

### Step

```toml
[step.copy-ignored]
include = [".env", "target/"]   # Used in place of .worktreeinclude; unset by default
exclude = []           # Additional excludes (e.g., [".cache/", ".turbo/"])
reflink-only = false   # Skip copying when copy-on-write reflinks are not supported
```

Built-in excludes (VCS metadata and tool-state directories) always apply; [the `wt step copy-ignored` docs](/step/#wt-step-copy-ignored) list them. User config and project config exclusions are combined; for `include` and `reflink-only`, user config overrides project config.

### User aliases

Command templates that run as `wt <name>`. See the [Extending Worktrunk guide](/extending/#aliases) for usage and flags.

```toml
[aliases]
greet = "echo Hello from {{ branch }}"
url = "echo http://localhost:{{ branch | hash_port }}"
```

Aliases defined here apply to all projects. For project-specific aliases, use the [project config](/config/#project-aliases) `[aliases]` section instead.

### User project-specific settings

User config can include a `[projects]` table for project-specific settings — worktree layout, setting overrides, anything else — separate from the [project config](/config/#project-configuration) shared with teammates.

Entries are keyed by project identifier — `<host>/<owner>/<repo>` derived from the primary remote URL (no `.git` suffix; an explicit port other than SSH's default 22 stays with the host, as in `gitlab.example.com:2222/team/project`), or the canonical repo path when there is no remote. Run `wt config show` inside the repo to see the identifier for the current project; it appears in the `PROJECT CONFIG` section as `Identifier: …`.

Each setting here replaces the global one, lists included; hooks, aliases, and `step.copy-ignored.exclude` append instead, global first. See [how the layers rank](/config/#precedence).

```toml
[projects."github.com/user/repo"]
worktree-path = ".worktrees/{{ branch | sanitize }}"
list.full = true
merge.squash = false
remove.delete-branch = false
pre-start.env = "cp .env.example .env"
step.copy-ignored.exclude = [".repo-local-cache/"]
aliases.deploy = "make deploy BRANCH={{ branch }}"
```

#### Matching several repositories with one entry

A key containing `*` matches any run of characters, `/` included, so one entry covers a whole host or namespace — including nested groups. `*` is the only wildcard; every other character, `.` among them, is literal.

```toml
# Every repository on a self-hosted forge whose hostname carries no brand
[projects."git.company.example/*"]
forge.platform = "gitlab"

# Everything under one namespace shares a layout
[projects."git.company.example/platform/*"]
worktree-path = ".worktrees/{{ branch | sanitize }}"
```

Every matching entry applies, least- to most-specific, following the rule above: a more specific entry — `git.company.example/platform/*` over `git.company.example/*` — wins where both set the same setting, while hooks and aliases from every matching entry all run, least-specific first. A literal key is the most specific of all; specificity is the count of non-`*` characters in the key. End a host-wide key with `/*` — a bare `git.company.example*` also covers hosts whose names merely start with that string. A remote on a non-default SSH port carries the port in its identifier, so its host-wide key is `git.company.example:2222/*`.

Entries in `approvals.toml` match the same way, so a hand-written pattern entry approves its commands for every repository it covers.

#### Forge platform per host

`forge` names the forge for the matched repositories — the user-level counterpart of the project config's [forge platform](/config/#forge-platform) block, for a self-hosted host whose name carries no `github`, `gitlab`, or `gitea` for detection to read.

```toml
[projects."git.company.example/*"]
forge.platform = "gitlab"  # or "github", "gitea" (experimental), "azure-devops" (experimental)
```

A repository's own `[forge]` block still wins over any entry here.

Hooks support all three [hook forms](/hook/#hook-forms). A table runs multiple commands concurrently; an array-of-tables pipeline runs steps in sequence:

```toml
# Single command
[projects."github.com/user/repo"]
post-start = "mise trust"

# Multiple commands, running concurrently
[projects."github.com/user/repo".post-start]
mise = "mise trust"
server = "npm run dev"

# Pipeline: steps run in sequence
[[projects."github.com/user/repo".post-start]]
install = "npm ci"

[[projects."github.com/user/repo".post-start]]
build = "npm run build"
server = "npm run dev"
```

### Custom prompt templates

Templates use [minijinja](https://docs.rs/minijinja/) syntax.

#### Commit template

Available variables:

- `{{ git_diff }}`, `{{ git_diff_stat }}` — diff content
- `{{ branch }}`, `{{ repo }}` — context
- `{{ recent_commits }}` — recent commit messages
- `{{ user_guidance }}`, `{{ project_guidance }}` — rendered append fragments (see [Appending to the prompt](/config/#appending-to-the-prompt))

Default template:

<!-- DEFAULT_TEMPLATE_START -->
```toml
[commit.generation]
template = """
<task>Write a commit message for the staged changes below.</task>

<format>
- Subject line under 50 chars
- For material changes, add a blank line then a body paragraph explaining the change
- Output only the commit message, no quotes or code blocks
</format>

<style>
- Imperative mood: "Add feature" not "Added feature"
- Match recent commit style (conventional commits if used)
- Describe the change, not the intent or benefit
</style>
{% if user_guidance %}
<user-guidance>
{{ user_guidance }}
</user-guidance>
{% endif %}{% if project_guidance %}
<project-guidance>
{{ project_guidance }}
</project-guidance>
{% endif %}
<diffstat>
{{ git_diff_stat }}
</diffstat>

<diff>
{{ git_diff }}
</diff>

<context>
Branch: {{ branch }}
{% if recent_commits %}<recent_commits>
{% for commit in recent_commits %}- {{ commit }}
{% endfor %}</recent_commits>{% endif %}
</context>

"""
```
<!-- DEFAULT_TEMPLATE_END -->

#### Squash template

Available variables (in addition to commit template variables):

- `{{ commit_details }}` — list of commits being squashed; each renders as its subject and exposes `.subject` / `.body`
- `{{ target_branch }}` — merge target branch

Default template:

<!-- DEFAULT_SQUASH_TEMPLATE_START -->
```toml
[commit.generation]
squash-template = """
<task>Write a commit message for the change in <diff>, which is everything the squash will record. <commits> lists what it folds in.</task>

<format>
- Subject line under 50 chars
- For material changes, add a blank line then a body paragraph explaining the change
- Output only the commit message, no quotes or code blocks
</format>

<style>
- Imperative mood: "Add feature" not "Added feature"
- Match the style of commits being squashed (conventional commits if used)
- Describe the change, not the intent or benefit
</style>
{% if user_guidance %}
<user-guidance>
{{ user_guidance }}
</user-guidance>
{% endif %}{% if project_guidance %}
<project-guidance>
{{ project_guidance }}
</project-guidance>
{% endif %}
<commits branch="{{ branch }}" target="{{ target_branch }}">
{% for detail in commit_details %}- {{ detail.subject }}
{% endfor %}</commits>

<diffstat>
{{ git_diff_stat }}
</diffstat>

<diff>
{{ git_diff }}
</diff>

"""
```
<!-- DEFAULT_SQUASH_TEMPLATE_END -->

#### Appending to the prompt

`template-append` adds personal conventions to the commit and squash prompts without restating the whole template:

```toml
[commit.generation]
template-append = """
- Explain the rationale in the body, not just the change
"""
```

See [the LLM commits guide](/llm-commits/#appending-to-the-prompt) for how the fragment renders and its project-config counterpart.

## User hooks

See [`wt hook`](/hook/) for hook types, execution order, template variables, and examples. User hooks apply to all projects; [project hooks](/config/#project-hooks) apply only to that repository.
<!-- USER_CONFIG_END -->
<!-- PROJECT_CONFIG_START -->
# Project Configuration

Project configuration lets teams share repository-specific settings — hooks, dev server URLs, and other defaults. The file lives in `.config/wt.toml` and is typically checked into version control.

To create a starter file with commented-out examples, run `wt config create --project`.

To keep a repository's project config out of the repository, point [`project-config`](/config/#private-project-config) in user config at a file of your own.

## Project hooks

Project hooks apply to this repository only. See [`wt hook`](/hook/) for hook types, execution order, and examples.

```toml
pre-start = "npm ci"
post-start = "npm run dev"
pre-merge = "npm test"
```

## Dev server URL

URL column in `wt list` (dimmed when port not listening). Supports the same
variables as [custom columns](/config/#custom-columns) (`branch`, `repo`,
`worktree_name`, `vars.*`, `git.branch.*`, …):

```toml
[list]
url = "http://localhost:{{ branch | hash_port }}"
```

## Forge platform

The forge is read from the remote's hostname: any host carrying `github`, `gitlab`, or `gitea` anywhere in it, plus the Azure DevOps service domains. Name the forge explicitly for a host carrying none of those, such as a Forgejo instance at `forge.example.com`:

```toml
[forge]
platform = "github"  # or "gitlab", "gitea" (experimental), "azure-devops" (experimental)
```

`gh` and `glab` find the forge host from the remote URL, following an SSH host alias to its `HostName` in `~/.ssh/config`. CI status for a GitHub branch without a PR is the exception: it reaches a GitHub Enterprise host only when the remote URL names that host and `gh` is logged in there.

When many repositories share one self-hosted host, name it once in user config with a [pattern-keyed `[projects]` entry](/config/#user-project-specific-settings) instead of repeating this block in each repo. A repository's own `[forge]` still wins.

## Commit-message append

`template-append` adds project-wide conventions to the LLM commit and squash prompts, shared so every teammate's LLM sees the same style guide:

```toml
[commit.generation]
template-append = """
- Use conventional commits (feat:, fix:, docs:, …)
- Reference the relevant issue ID in the body
"""
```

The first time the fragment is used (and whenever it changes), `wt` prompts the user to approve it — the same one-shot gate as project-defined hooks. Only `template-append` is honored from the project file; the LLM command and the main prompt template stay in [user config](/config/). See [the LLM commits guide](/llm-commits/#appending-to-the-prompt) for how the fragment renders.

## Copy-ignored excludes

Include patterns, additional excludes, and copy-on-write settings for `wt step copy-ignored`:

```toml
[step.copy-ignored]
include = [".env", "node_modules/", "target/"]   # Used in place of .worktreeinclude
exclude = [".cache/", ".turbo/"]
reflink-only = false   # Skip copying when copy-on-write reflinks are not supported
```

Built-in excludes (VCS metadata and tool-state directories) always apply; [the `wt step copy-ignored` docs](/step/#wt-step-copy-ignored) list them. User config and project config exclusions are combined; for `include` and `reflink-only`, user config overrides project config.

## Project aliases

Command templates that run as `wt <name>`. See the [Extending Worktrunk guide](/extending/#aliases) for usage and flags.

```toml
[aliases]
deploy = "make deploy BRANCH={{ branch }}"
url = "echo http://localhost:{{ branch | hash_port }}"
```

Aliases defined here are shared with teammates. For personal aliases, use the [user config](/config/#user-aliases) `[aliases]` section instead.
<!-- PROJECT_CONFIG_END -->

# Shell Integration

See [`wt config shell`](#wt-config-shell) for setup, activation, and current-shell diagnostics.

### First-run prompts

On first run without shell integration, Worktrunk offers to install it. On first commit without LLM configuration, it offers to configure a detected tool (`claude`, `codex`, `opencode`). Declining sets `skip-shell-integration-prompt` or `skip-commit-generation-prompt` automatically.

# Other

## Environment variables

All user config options can be overridden with environment variables using the `WORKTRUNK_` prefix.

### Naming convention

Config keys use kebab-case (`worktree-path`), while env vars use SCREAMING_SNAKE_CASE (`WORKTRUNK_WORKTREE_PATH`). The conversion happens automatically.

For nested config sections, use double underscores to separate levels:

| Config | Environment Variable |
|--------|---------------------|
| `worktree-path` | `WORKTRUNK_WORKTREE_PATH` |
| `commit.generation.command` | `WORKTRUNK_COMMIT__GENERATION__COMMAND` |
| `commit.stage` | `WORKTRUNK_COMMIT__STAGE` |
| `list.columns` | `WORKTRUNK_LIST__COLUMNS` |

Settings that take only a list are written as a TOML array:

```console
$ WORKTRUNK_LIST__COLUMNS='["branch", "ci"]' wt list
```

### Example: CI/testing override

Override the LLM command in CI to use a mock:

```console
$ WORKTRUNK_COMMIT__GENERATION__COMMAND="echo 'test: automated commit'" wt merge
```

### Other environment variables

| Variable | Purpose |
|----------|---------|
| `WORKTRUNK_BIN` | Override binary path for shell wrappers; useful for testing dev builds |
| `WORKTRUNK_CONFIG_PATH` | Override user config file location |
| `WORKTRUNK_SYSTEM_CONFIG_PATH` | Override system config file location |
| `WORKTRUNK_PROJECT_CONFIG_PATH` | Override project config file location (defaults to `.config/wt.toml`); relative paths resolve from the worktree root |
| `WORKTRUNK_MAX_CONCURRENT_COMMANDS` | Max parallel git commands (default: 32). Lower if hitting file descriptor limits. |
| `WORKTRUNK_VERBOSE` | Verbosity level (`0`/`1`/`2`), like `-v`/`-vv` but applied to every command, including shell completion, which no flag can reach; background hooks don't inherit it |
| `RUST_LOG` | Logging directive (e.g. `worktrunk=debug`); overrides the verbosity baseline for what reaches stderr |
| `NO_COLOR` | Disable colored output ([standard](https://no-color.org/)) |
| `CLICOLOR_FORCE` | Force colored output even when not a TTY |

## Inline config overrides (`--config-set`)

`--config-set <toml>` overrides any user config key for a single invocation. The value is a TOML fragment, so arrays and tables work directly; the flag is global (works before or after the subcommand), repeatable, and a later `--config-set` replaces an earlier one for the same key.

```console
$ wt --config-set list.full=true list
$ wt step copy-ignored --config-set 'step.copy-ignored.exclude=["target", "dist"]'
```

This composes with aliases — an alias body can invoke `wt --config-set … <command>` to render a named view without changing the saved config.

## Precedence

Sources closer to the invocation rank higher (user config above system config), and within a config file a [project entry](/config/#user-project-specific-settings) outranks the global key of the same name. So `worktree-path` comes from the first of these that sets it:

1. `--config-set 'worktree-path = …'`
2. `WORKTRUNK_WORKTREE_PATH`
3. `[projects."github.com/owner/repo"]` in the config file
4. global `worktree-path` in the config file

A `--config-set` that names a project entry is both the highest layer and the most specific key, so it beats the same flag's global key:

```console
$ wt --config-set 'projects."github.com/owner/repo".worktree-path = "/tmp/scratch"' switch --create feature
```

Hooks, aliases and `step.copy-ignored.exclude` accumulate rather than replace, so an env-set hook and a project's hook both run.

## Editor schemas

For validation and completion in editors that support TOML schemas (such as Taplo or Tombi), start the file with `#:schema https://worktrunk.dev/schema/user-config.json` (user config) or `#:schema https://worktrunk.dev/schema/project-config.json` (project config).
<!-- subdoc: shell -->
<!-- subdoc: show -->
<!-- subdoc: update -->
<!-- subdoc: approvals -->
<!-- subdoc: alias -->
<!-- subdoc: state -->"#)]
    Config {
        #[command(subcommand)]
        action: ConfigCommand,
    },

    /// Complete a detached branch deletion after worktree removal.
    #[command(name = "_delete-branch-if-safe", hide = true)]
    InternalDeleteBranchIfSafe {
        #[arg(long, value_parser = non_empty_branch)]
        branch: String,
        #[arg(long)]
        target: String,
        #[arg(
            long,
            required_unless_present = "force_delete",
            conflicts_with = "force_delete"
        )]
        expected_tip: Option<String>,
        #[arg(long)]
        force_delete: bool,
    },

    /// Delete the worktrees staged in this repository's trash directory.
    #[command(name = "_drain-trash", hide = true)]
    InternalDrainTrash,

    /// Run a custom `wt-<name>` command found on PATH.
    ///
    /// Captured by clap when the first positional argument doesn't match any
    /// built-in subcommand. The first element of the vec is the subcommand name;
    /// the rest are the arguments to pass through. See `commands::custom`.
    #[command(external_subcommand)]
    Custom(Vec<OsString>),
}

#[cfg(test)]
mod tests {
    use super::{non_empty_branch, resolve_version};

    #[test]
    fn non_empty_branch_rejects_blank() {
        assert_eq!(non_empty_branch("feature").unwrap(), "feature");
        assert!(non_empty_branch("").is_err());
        assert!(non_empty_branch("   ").is_err());
    }

    #[test]
    fn resolve_version_uses_git_describe_when_available() {
        assert_eq!(
            resolve_version(Some("v0.8.5-3-gabcdef"), "0.8.5"),
            "v0.8.5-3-gabcdef"
        );
    }

    #[test]
    fn resolve_version_falls_back_when_git_describe_idempotent() {
        // vergen emits an IDEMPOTENT placeholder for non-reproducible builds.
        assert_eq!(
            resolve_version(Some("VERGEN_IDEMPOTENT_OUTPUT"), "0.8.5"),
            "0.8.5"
        );
    }

    #[test]
    fn resolve_version_falls_back_when_git_describe_unavailable() {
        // vergen 10.1+ emits this placeholder when a `VERGEN_IDEMPOTENT` build
        // has no git history (e.g. nixpkgs building from a source tarball).
        assert_eq!(
            resolve_version(Some("VERGEN_UNAVAILABLE"), "0.8.5"),
            "0.8.5"
        );
    }

    #[test]
    fn resolve_version_falls_back_when_git_describe_absent() {
        // Building from the crates.io package archive: no git worktree, so the
        // build script never sets VERGEN_GIT_DESCRIBE (#3123).
        assert_eq!(resolve_version(None, "0.59.0"), "0.59.0");
    }
}
