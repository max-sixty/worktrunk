//! Foreground execution for prepared hook and alias pipelines.
//!
//! Prepared commands retain their configured identity; templates render just
//! before execution so earlier steps can update variables. This layer owns
//! announcements and failure policy. The process runner owns child status and
//! cancellation, and error wrappers preserve that typed source chain.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use color_print::cformat;
use serde::{Deserialize, Serialize};
use worktrunk::HookType;
use worktrunk::config::{
    Command, CommandConfig, HookStep, TemplateContext, TemplateExpandError, UserConfig, VarScope,
    VarsMode, format_hook_variables, validate_template_syntax,
};
use worktrunk::git::{ErrorExt, Repository, WorktrunkError};
use worktrunk::path::{format_path_for_display, to_posix_path};
use worktrunk::shell_exec::ShellEscapeMode;
use worktrunk::styling::{
    eprintln, format_bash_with_gutter, format_with_gutter, info_message, progress_message,
    verbosity,
};
use worktrunk::trace::Span;

use super::format_command_label;
use crate::output::concurrent::{ConcurrentCommand, render_prefixes, run_concurrent_commands};
use crate::output::{DirectivePassthrough, execute_shell_command};
use worktrunk::config::HookSource;

#[derive(Debug, Serialize, Deserialize)]
pub struct PreparedCommand {
    pub name: Option<String>,
    /// Raw template, rendered against `context` when the command runs.
    /// Execution paths reject what the frozen context already decides via
    /// [`PreparedPipeline::validated`]; rendering is deferred so `vars.*` set
    /// by earlier pipeline steps are read fresh from git config.
    pub template: String,
    /// Template variables, frozen at preparation. Serialized to JSON only at
    /// the process boundary (the background pipeline spec).
    pub context: TemplateContext,
    /// The hook's starting commit before CLI template overrides apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_head: Option<String>,
    /// Hook identity from [`HookSource::hook_label`], or the alias name.
    pub template_name: String,
    /// Label for the per-command announcement summary and render span.
    /// For hooks: `"user:foo"` for named, `"user"` for unnamed. For aliases: alias name.
    pub label: String,
}

/// A step in a prepared pipeline, mirroring `HookStep`.
#[derive(Debug, Serialize, Deserialize)]
pub enum PreparedStep {
    Single(PreparedCommand),
    Concurrent(Vec<PreparedCommand>),
}

impl PreparedStep {
    /// Flatten into a vec of commands (Single becomes a one-element vec).
    pub fn into_commands(self) -> Vec<PreparedCommand> {
        match self {
            Self::Single(cmd) => vec![cmd],
            Self::Concurrent(cmds) => cmds,
        }
    }

    /// Borrow the step's commands (Single becomes a one-element slice).
    pub fn commands(&self) -> &[PreparedCommand] {
        match self {
            Self::Single(cmd) => std::slice::from_ref(cmd),
            Self::Concurrent(cmds) => cmds,
        }
    }
}

/// Wraps a command failure into the final error.
///
/// Receives the failing command and its original error, retaining typed status
/// and the source of spawn failures. Signal-derived errors bypass this
/// wrapper and short-circuit to `Interrupted` — see
/// [`command_error`] for the rationale.
///
/// `Send + Sync` so a pipeline can run on its own thread while another runs
/// alongside it (`run_post_hooks_foreground`).
pub type ErrorWrapper = Box<dyn Fn(&PreparedCommand, anyhow::Error) -> anyhow::Error + Send + Sync>;

/// What kind of pipeline a sourced step belongs to.
///
/// Supplied at conversion time (`sourced_steps_to_foreground`) so a single
/// `SourcedStep` shape can be produced by both alias and hook resolution.
/// Drives announce policy, stdout redirection, and error wrapping at
/// conversion time, plus the `commands.jsonl` trace label (`log_label`) and
/// git-discovery scrubbing (`is_hook`) at execution. Hook-only metadata
/// (`hook_type`, `display_path`) lives on the `Hook` variant — it's
/// per-pipeline, not per-step, so the per-step shape stays neutral.
#[derive(Clone)]
pub enum PipelineKind {
    Hook {
        hook_type: HookType,
        display_path: Option<PathBuf>,
    },
    Alias {
        name: String,
    },
}

impl PipelineKind {
    /// Log label for command tracing: hooks log as `"{hook_type} {label}"`
    /// (e.g. `"pre-merge user:foo"`); aliases skip per-command logging.
    fn log_label(&self, cmd: &PreparedCommand) -> Option<String> {
        match self {
            Self::Hook { hook_type, .. } => Some(format!("{hook_type} {}", cmd.label)),
            Self::Alias { .. } => None,
        }
    }

    /// Whether this pipeline is a hook (vs an alias). Hooks scrub inherited
    /// git-discovery env vars from their children so a hook's `git` commands
    /// resolve against the worktree wt targets, not an inherited `GIT_DIR`
    /// (issue #3373).
    fn is_hook(&self) -> bool {
        matches!(self, Self::Hook { .. })
    }
}

/// Whether a foreground pipeline owns the caller's input.
///
/// An exclusive pipeline inherits stdin for interactive input. A pipeline
/// running alongside another input consumer must read EOF instead. Foreground
/// process-group membership is independent of this input allocation.
#[derive(Clone, Copy, Debug)]
pub enum ForegroundStdin {
    Inherit,
    /// [`Self::Inherit`] for the command's final interactive child, which also
    /// owns a terminal Ctrl-C as input
    /// ([`worktrunk::shell_exec::TerminalInterrupt::ChildInput`]).
    HandOff,
    Closed,
}

/// A pipeline step ready for foreground execution, with rendering / error policy.
pub struct ForegroundStep {
    pub step: PreparedStep,
    pub stdin: ForegroundStdin,
    /// Which pipeline this step belongs to. Drives how each command is
    /// announced before execution: hooks render a per-command "Running …"
    /// line plus the bash gutter; aliases stay silent (the caller emits one
    /// pipeline summary line).
    pub announce: PipelineKind,
    pub source: HookSource,
    /// Merge the child's stdout onto wt's stderr (`true`, hooks) or pass it
    /// through unchanged (`false`, aliases). Hooks merge so their output stays
    /// ordered with wt's own stderr "Running …" lines; aliases pass through so
    /// `wt <alias> | …` remains usable in scripts (#2478).
    pub redirect_stdout_to_stderr: bool,
    /// Wraps a per-command failure into the final error returned to the caller.
    pub error_wrapper: ErrorWrapper,
    /// Per-step directive passthrough. Every step carries the same
    /// `DirectivePassthrough::inherit_from_env()` — the CD file, so a nested
    /// `wt switch` can still move the parent shell. The source-dependent EXEC
    /// passthrough this field used to select is gone (#3977); the shape stays
    /// per-step because that is where the pipeline builds it.
    pub directives: DirectivePassthrough,
    /// Line prefixes for the step's commands, one per command, when the
    /// pipeline's output shares the terminal with another pipeline running at
    /// the same time. Every command, a single one included, then runs through
    /// the prefixed-line executor: each line of its output starts with its
    /// prefix, and it reads empty stdin. `None` gives a single command the
    /// terminal.
    pub prefixes: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug)]
pub struct CommandContext<'a> {
    /// The repository, rooted at the worktree this operation acts on.
    ///
    /// For invocation-resolved hooks (`pre-commit`, `post-commit`, `pre-switch`,
    /// `wt hook`) this field is load-bearing: `ctx.repo.load_project_config()`
    /// is how such a hook gets its `.config/wt.toml`, so whichever worktree
    /// `repo` is rooted at decides which file is read. Plan-backed hooks carry
    /// their commands in an `ApprovedHookPlan` and use `repo` only to render.
    /// The per-hook mapping is the spec in the [`super::hooks`] module docs.
    pub repo: &'a Repository,
    pub config: &'a UserConfig,
    /// Current branch name, if on a branch (None in detached HEAD state).
    pub branch: Option<&'a str>,
    pub worktree_path: &'a Path,
    pub yes: bool,
    pub stdin: ForegroundStdin,
    /// Template bindings applied after the base context is built: a manual
    /// `wt hook <type>`'s `--KEY=VALUE` bindings and forwarded `args`. Kept
    /// apart from `extra_vars` so a `--commit=…` binding can't change the
    /// starting commit a hook log records.
    template_overrides: &'a [(&'a str, &'a str)],
}

impl<'a> CommandContext<'a> {
    pub fn new(
        repo: &'a Repository,
        config: &'a UserConfig,
        branch: Option<&'a str>,
        worktree_path: &'a Path,
        yes: bool,
    ) -> Self {
        Self {
            repo,
            config,
            branch,
            worktree_path,
            yes,
            stdin: ForegroundStdin::Inherit,
            template_overrides: &[],
        }
    }

    pub(super) fn with_template_overrides(mut self, overrides: &'a [(&'a str, &'a str)]) -> Self {
        self.template_overrides = overrides;
        self
    }

    /// Set input ownership when the caller runs this pipeline concurrently.
    pub fn with_stdin(mut self, stdin: ForegroundStdin) -> Self {
        self.stdin = stdin;
        self
    }

    /// Get the project identifier for per-project config lookup.
    ///
    /// Uses the remote URL if available, otherwise the canonical repository path.
    /// Returns None only if the path is not valid UTF-8.
    pub fn project_id(&self) -> Option<worktrunk::config::ProjectId> {
        self.repo.project_identifier().ok()
    }

    /// Get the commit generation config, merging project-specific settings.
    pub fn commit_generation(&self) -> worktrunk::config::CommitGenerationConfig {
        self.config.commit_generation(self.project_id().as_ref())
    }
}

/// Resolve the template variables for one command invocation.
///
/// The sole producer of [`TemplateContext`], which owns what happens to the
/// result: expansion, the JSON a `wt step for-each` child reads on stdin, the
/// `-v` table.
///
/// `scope` decides how much to resolve. [`VarScope::Referenced`] skips the git
/// lookups behind vars the templates don't name (`var_commit` rev-parse,
/// `var_default_branch` cold detection, `branch().upstream()`), and follows
/// from who reads the finished context, not from what kind of command is
/// running:
///
/// - **`Referenced`** when only the templates read it. A var they don't name
///   would be computed and discarded. Aliases pass `referenced_vars_for_config`
///   (extended via `alias_context_filter`); `wt switch --execute` passes
///   `referenced_vars_for_templates` over its command and trailing args.
/// - **`All`** when something reads keys the `{{ }}` templates never mention.
///   Either the child receives the whole context as JSON on stdin and may pull
///   keys out of it (e.g. via `jq`) — `wt step for-each` — or the command's
///   output *is* the variable listing, which filtering would narrow to what the
///   body happens to reference: `wt step eval -v`, and the hook pipeline's own
///   `format_hook_variables` table.
///
/// The hook pipeline's reader is conditional, so its `All` in [`prepare_steps`]
/// buys nothing at default verbosity — `format_hook_variables` renders only at
/// `verbosity() >= 1`. A hook whose templates name nothing but `{{ branch }}`
/// still pays for `rev-parse --verify`, `primary_worktree()`,
/// `primary_remote()`, and `default_branch()`, whose first call per repo may
/// reach `git ls-remote`. Narrowing it wants a scope that varies with
/// verbosity, or a separate entry point for the paths that list or preview;
/// neither belongs in the change that removed the JSON reader.
///
/// The template-preview paths (`render_hook_commands`, `wt config alias`) fit
/// neither case and still pass `All`: they expand and print one line per
/// configured command, so filtering would be correct but saves nothing an
/// interactive display would notice.
/// Populate repository-level template variables (`REPO_VARS`) gated by `scope`.
///
/// Shared by [`build_hook_context`] and [`crate::commands::list::custom_columns::expand_list_templates`]
/// so hooks, aliases, custom list columns, and `[list] url` resolve every
/// repository variable identically.
pub(crate) fn insert_repo_vars(
    map: &mut HashMap<String, String>,
    repo: &Repository,
    scope: VarScope<'_>,
) {
    if (scope.wants("repo") || scope.wants("repo_path"))
        && let Ok(repo_root) = repo.repo_path()
    {
        if scope.wants("repo") {
            let repo_name = repo_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown");
            map.insert("repo".into(), repo_name.into());
        }
        if scope.wants("repo_path") {
            map.insert(
                "repo_path".into(),
                to_posix_path(&repo_root.to_string_lossy()),
            );
        }
    }

    if (scope.wants("owner") || scope.wants("remote_repo"))
        && let Some(parsed_remote) = repo.primary_remote_parsed_url()
    {
        if scope.wants("owner") {
            map.insert("owner".into(), parsed_remote.owner().to_string());
        }
        if scope.wants("remote_repo") {
            map.insert("remote_repo".into(), parsed_remote.repo().to_string());
        }
    }

    if scope.wants("default_branch") {
        let _span = Span::new("var_default_branch");
        if let Some(default_branch) = repo.default_branch() {
            map.insert("default_branch".into(), default_branch);
        }
    }

    if scope.wants("primary_worktree_path") {
        let _span = Span::new("var_primary_worktree");
        if let Ok(Some(path)) = repo.primary_worktree() {
            map.insert(
                "primary_worktree_path".into(),
                to_posix_path(&path.to_string_lossy()),
            );
        }
    }

    if scope.wants("remote") || scope.wants("remote_url") {
        let _span = Span::new("var_remote");
        if let Ok(remote) = repo.primary_remote() {
            if scope.wants("remote") {
                map.insert("remote".into(), remote.clone());
            }
            if scope.wants("remote_url")
                && let Some(url) = repo.remote_url(&remote)
            {
                map.insert("remote_url".into(), url);
            }
        }
    }
}

pub fn build_hook_context(
    ctx: &CommandContext<'_>,
    extra_vars: &[(&str, &str)],
    scope: VarScope<'_>,
) -> Result<TemplateContext> {
    let repo_root = ctx.repo.repo_path()?;
    let repo_name = repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");

    // Convert paths to POSIX format for Git Bash compatibility on Windows.
    // This avoids shell escaping of `:` and `\` characters in Windows paths.
    let worktree = to_posix_path(&ctx.worktree_path.to_string_lossy());
    let worktree_name = ctx
        .worktree_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");

    let repo_path = to_posix_path(&repo_root.to_string_lossy());

    // Cheap vars (already in scope, no I/O) are populated unconditionally —
    // skipping them saves no work and would just turn the verbose table's
    // `(unused)` label into noise. Only the expensive blocks below
    // (subprocesses, git config / remote lookups) consult `scope`.
    let mut map = HashMap::new();
    map.insert("repo".into(), repo_name.into());
    // A detached worktree has no branch, so `branch` stays unset and
    // `{% if branch %}` guards it the way every other optional variable is
    // guarded. The old `HEAD` fallback was worse than useless: it is a string
    // git resolves as a ref, so a guard passed and the command ran against the
    // wrong thing (issue #4009). Unset also agrees with `wt list --json`,
    // which reports `branch: null` for the same worktree.
    if let Some(branch) = ctx.branch {
        map.insert("branch".into(), branch.into());
    }
    map.insert("worktree_name".into(), worktree_name.into());
    map.insert("repo_path".into(), repo_path);
    map.insert("worktree_path".into(), worktree);

    if let Some(parsed_remote) = ctx.repo.primary_remote_parsed_url() {
        map.insert("owner".into(), parsed_remote.owner().to_string());
        map.insert("remote_repo".into(), parsed_remote.repo().to_string());
    }

    insert_repo_vars(&mut map, ctx.repo, scope);

    // Resolve commit from the Active branch, not HEAD at discovery path.
    // This ensures {{ commit }} follows the Active branch even when the
    // CommandContext points to a different worktree than where we're running.
    // Detached HEAD (`ctx.branch == None`) must read HEAD from
    // `ctx.worktree_path`, not the running worktree: `wt step for-each`
    // iterates over sibling worktrees, and a sibling on detached HEAD has a
    // different HEAD than the worktree `wt` runs in. Use the full local ref
    // for a named branch so a tag with the same name cannot shadow it.
    if scope.wants("commit") || scope.wants("short_commit") {
        let _span = Span::new("var_commit");
        let commit = match ctx.branch {
            Some(branch) => ctx
                .repo
                .run_command(&[
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("refs/heads/{branch}"),
                ])
                .ok()
                .map(|s| s.trim().to_owned()),
            None => ctx
                .repo
                .worktree_at(ctx.worktree_path)
                .head_sha()
                .ok()
                .flatten(),
        };
        if let Some(commit) = commit {
            if scope.wants("short_commit")
                && let Ok(short) = ctx.repo.short_sha(&commit)
            {
                map.insert("short_commit".into(), short);
            }
            if scope.wants("commit") {
                map.insert("commit".into(), commit);
            }
        }
    }

    if scope.wants("upstream")
        && let Some(branch) = ctx.branch
        && let Ok(Some(upstream)) = ctx.repo.branch(branch).upstream()
    {
        map.insert("upstream".into(), upstream);
    }

    // Execution directory — always where the hook command runs, even when
    // worktree_path points to an Active identity that doesn't exist on disk.
    map.insert(
        "cwd".into(),
        to_posix_path(&ctx.worktree_path.to_string_lossy()),
    );

    // Caller-set bindings (e.g., merge target, switch base, alias args).
    // Aliases pre-filter via `AliasOptions::parse`, hooks pass everything;
    // either way the value is already computed, so insert unconditionally.
    for (k, v) in extra_vars {
        map.insert((*k).into(), (*v).into());
    }

    Ok(TemplateContext::from_vars(map))
}

/// Drain a sequence of command results, returning the first error.
///
/// All items are consumed before returning, so callers can be sure every
/// spawned child has been waited on even when one item already errored. Used
/// by background pipelines' concurrent groups (`run_pipeline`).
pub fn wait_first_error<E>(
    results: impl IntoIterator<Item = std::result::Result<(), E>>,
) -> std::result::Result<(), E> {
    let mut first = None;
    for r in results {
        if let Err(e) = r
            && first.is_none()
        {
            first = Some(e);
        }
    }
    first.map_or(Ok(()), Err)
}

/// Expand a shell-command template against a context.
///
/// Fixes [`ShellEscapeMode::Posix`]: every caller (foreground hooks, background
/// pipelines, aliases) interpolates the result into a command line run
/// through `Cmd::shell` (`sh`/Git Bash), which is always POSIX — unlike the
/// `--execute` payload, this never reaches a PowerShell wrapper. Every
/// execution path renders just before the command runs so prior steps can
/// set `vars.*` via git config.
pub fn expand_shell_template(
    template: &str,
    context: &TemplateContext,
    repo: &Repository,
    label: &str,
) -> Result<String> {
    Ok(context.expand(template, ShellEscapeMode::Posix, repo, label)?)
}

/// Resolve the shell string to execute for a prepared command.
///
/// Templates render at execution time against the frozen `context`, so they
/// see fresh git-config state (`vars.*` set by earlier steps). A template that
/// fails to render fails the command, through `error_wrapper`.
fn resolve_command_str(
    cmd: &PreparedCommand,
    repo: &Repository,
    error_wrapper: &ErrorWrapper,
) -> Result<String> {
    let _span = Span::new(format!("template_render:{}", cmd.label));
    expand_shell_template(&cmd.template, &cmd.context, repo, &cmd.template_name)
        .map_err(|err| command_error(err, cmd, error_wrapper))
}

/// Render a template for dry-run / preview display.
///
/// Everything renders against `context` as it would at execution time, except
/// `{{ vars.<key> }}`, which renders back as itself: those values are read from
/// git config when the step runs, possibly written by an earlier step, so a
/// value resolved now could differ from the one the run uses. Expansion is
/// side-effect-free, so previewing never perturbs the real run.
pub fn render_template_preview(
    template: &str,
    context: &TemplateContext,
    repo: &Repository,
    name: &str,
) -> Result<String> {
    Ok(context.expand_with(
        template,
        ShellEscapeMode::Posix,
        repo,
        name,
        VarsMode::Literal,
    )?)
}

/// Execute a pipeline of prepared steps in the foreground.
///
/// This is the canonical foreground execution path for both hooks and aliases.
/// Handles serial/concurrent step execution, per-command announcement,
/// execution-time template rendering, and error wrapping. The first failure
/// stops the pipeline.
///
/// `Single` steps run one at a time; `Concurrent` steps run all their
/// commands in parallel via the prefixed-line executor, which a `Single` step
/// with [`ForegroundStep::prefixes`] also runs through.
///
/// A terminal Ctrl-C wt receives during a step stops the pipeline. An alias is
/// the whole command, so its last `Single` step with inherited input is the
/// command's final interactive child instead ([`ForegroundStdin::HandOff`]).
pub fn execute_pipeline_foreground(
    steps: &[ForegroundStep],
    repo: &Repository,
    wt_path: &Path,
) -> anyhow::Result<()> {
    for (index, fg_step) in steps.iter().enumerate() {
        match &fg_step.step {
            PreparedStep::Single(cmd) if fg_step.prefixes.is_none() => {
                let stdin = match fg_step.stdin {
                    ForegroundStdin::Inherit
                        if index + 1 == steps.len() && !fg_step.announce.is_hook() =>
                    {
                        ForegroundStdin::HandOff
                    }
                    stdin => stdin,
                };
                run_one_command(cmd, fg_step, stdin, repo, wt_path)?;
            }
            step => run_concurrent_group(step.commands(), fg_step, repo, wt_path)?,
        }
    }
    Ok(())
}

/// Run every command in a step via the prefixed-line executor.
///
/// Expands all templates sequentially before spawning any thread (template
/// expansion reads git config; racing on reads would produce inconsistent
/// state), announces each command (per the step's `PipelineKind` — hooks
/// render per-command announcements, aliases only announce the outer group),
/// aborts before spawning if one fails to expand, then dispatches to
/// `run_concurrent_commands` which streams each child's output prefixed by its
/// label and waits for all to complete before folding outcomes. The prefixes
/// are the step's own ([`ForegroundStep::prefixes`]), or else the commands'
/// names, aligned within the group.
fn run_concurrent_group(
    cmds: &[PreparedCommand],
    fg_step: &ForegroundStep,
    repo: &Repository,
    wt_path: &Path,
) -> anyhow::Result<()> {
    let directives = &fg_step.directives;

    let mut admitted = Vec::new();
    for cmd in cmds {
        admitted.push((cmd, resolve_command_str(cmd, repo, &fg_step.error_wrapper)?));
    }

    for (cmd, command_str) in &admitted {
        announce_command(cmd, &fg_step.announce, fg_step.source, command_str);
    }

    // Both alias tables and hook tables name each command of a group (TOML
    // keys become `name`).
    let rendered;
    let prefixes = match &fg_step.prefixes {
        Some(prefixes) => prefixes,
        None => {
            rendered = render_prefixes(
                admitted
                    .iter()
                    .map(|(cmd, _)| cmd.name.as_deref().unwrap_or(&cmd.label)),
            );
            &rendered
        }
    };

    let log_labels: Vec<Option<String>> = admitted
        .iter()
        .map(|(cmd, _)| fg_step.announce.log_label(cmd))
        .collect();

    let scrub_git_discovery = fg_step.announce.is_hook();
    let specs: Vec<ConcurrentCommand<'_>> = (0..admitted.len())
        .map(|i| ConcurrentCommand {
            prefix: &prefixes[i],
            expanded: &admitted[i].1,
            working_dir: wt_path,
            log_label: log_labels[i].as_deref(),
            directives,
            scrub_git_discovery,
        })
        .collect();

    let outcomes = run_concurrent_commands(&specs)?;

    // `run_concurrent_commands` returns a signal wt received as its own error,
    // so each failure here is a child's own. The commands ran concurrently, so
    // their failures have no order. Report all but the first here; the first
    // is the group's error, whose status the command exits with and which
    // carries any hint.
    let mut errors = outcomes
        .into_iter()
        .zip(&admitted)
        .filter_map(|(outcome, (cmd, _))| {
            outcome.err().map(|err| (fg_step.error_wrapper)(cmd, err))
        });
    let Some(first) = errors.next() else {
        return Ok(());
    };
    for error in errors {
        crate::print_command_error(&error);
    }
    Err(first)
}

/// Execute a single prepared command: expand, announce, run, handle errors.
fn run_one_command(
    cmd: &PreparedCommand,
    fg_step: &ForegroundStep,
    stdin: ForegroundStdin,
    repo: &Repository,
    wt_path: &Path,
) -> anyhow::Result<()> {
    let directives = &fg_step.directives;

    let command_str = resolve_command_str(cmd, repo, &fg_step.error_wrapper)?;
    announce_command(cmd, &fg_step.announce, fg_step.source, &command_str);

    let log_label = fg_step.announce.log_label(cmd);
    let result = execute_shell_command(
        wt_path,
        &command_str,
        log_label.as_deref(),
        directives.clone(),
        stdin,
        fg_step.redirect_stdout_to_stderr,
        fg_step.announce.is_hook(),
    );

    result.map_err(|err| command_error(err, cmd, &fg_step.error_wrapper))
}

/// Announce a command before execution, formatted per the step's pipeline kind.
///
/// Hook pipelines emit a per-command "Running …" line plus a bash gutter
/// showing `command_str` — the rendered command about to run. Alias pipelines
/// emit nothing — the alias caller renders a single pipeline summary
/// externally.
fn announce_command(
    cmd: &PreparedCommand,
    kind: &PipelineKind,
    source: HookSource,
    command_str: &str,
) {
    let PipelineKind::Hook {
        hook_type,
        display_path,
    } = kind
    else {
        return;
    };

    let full_label = match &cmd.name {
        Some(_) => format_command_label(&hook_type.to_string(), Some(&cmd.label)),
        None => format!("Running {}", source.hook_label(*hook_type, None)),
    };
    let message = match display_path.as_deref() {
        Some(path) => {
            let path_display = format_path_for_display(path);
            cformat!("{full_label} @ <bold>{path_display}</>")
        }
        None => full_label,
    };
    let vars = if verbosity() >= 1 {
        format!(
            "{}\n{}\n",
            info_message(cformat!("<bold>{hook_type}</> template variables:")),
            format_with_gutter(&format_hook_variables(*hook_type, &cmd.context), None)
        )
    } else {
        String::new()
    };
    // One write keeps the announcement whole while another pipeline prints
    // alongside this one: anstream holds the stderr lock for the whole line.
    eprintln!(
        "{vars}{}\n{}",
        progress_message(message),
        format_bash_with_gutter(command_str)
    );
}

/// Build the standard `ErrorWrapper` for hook steps.
///
/// Retains expansion diagnostics; wraps execution failures in
/// `WorktrunkError::HookCommandFailed`. Signal errors short-circuit upstream
/// (see [`command_error`]).
pub fn hook_error_wrapper(
    hook_type: HookType,
    source: HookSource,
    show_template: bool,
) -> ErrorWrapper {
    Box::new(move |cmd, error| {
        // Expansion diagnostics already carry the full hook identity and template.
        if error.downcast_ref::<TemplateExpandError>().is_some() {
            return error;
        }
        WorktrunkError::HookCommandFailed {
            hook_type,
            source,
            command_name: cmd.name.clone(),
            template: show_template.then(|| cmd.template.clone()),
            error,
        }
        .into()
    })
}

/// Build the standard `ErrorWrapper` for alias steps.
///
/// Children that exit with a code surface under `AlreadyDisplayed` so `wt`
/// propagates the alias's exit status; the child reported its own failure.
/// A child that a signal ended surfaces as `Interrupted`, as a custom
/// subcommand does, so `wt` exits `128 + signal` and, for SIGINT or SIGTERM,
/// dies by that signal.
/// Anything else (template errors, spawn failures) is wrapped with the alias
/// and configured member names.
pub fn alias_error_wrapper(alias_name: String) -> ErrorWrapper {
    Box::new(move |cmd, error| {
        match error
            .chain()
            .find_map(|cause| cause.downcast_ref::<WorktrunkError>())
        {
            Some(WorktrunkError::ChildProcessExited {
                physical_signal: Some(signal),
                ..
            }) => WorktrunkError::Interrupted { signal: *signal }.into(),
            Some(
                WorktrunkError::ChildProcessExited { .. } | WorktrunkError::Interrupted { .. },
            ) => error.context(WorktrunkError::AlreadyDisplayed),
            _ => error.context(match &cmd.name {
                Some(name) => format!("Failed to run alias '{alias_name}' command '{name}'"),
                None => format!("Failed to run alias '{alias_name}'"),
            }),
        }
    })
}

/// The error a failed command ends its pipeline with, via the step's
/// `ErrorWrapper`.
///
/// A signal wt received while the command ran bypasses the wrapper: the error
/// is returned as `Interrupted` (exiting `128 + signal`) so every enclosing
/// loop aborts. See "Signal Handling" in the root `AGENTS.md`.
fn command_error(
    err: anyhow::Error,
    cmd: &PreparedCommand,
    error_wrapper: &ErrorWrapper,
) -> anyhow::Error {
    match err.interrupt_signal() {
        Some(signal) => WorktrunkError::Interrupted { signal }.into(),
        None => error_wrapper(cmd, err),
    }
}

/// Walk a config's pipeline structure, preparing each command.
///
/// Shared by hook and alias preparation: preserves the `Single` vs
/// `Concurrent` grouping from the config while `prepare` supplies the
/// per-command [`PreparedCommand`] (context construction and label naming
/// differ between hooks and aliases).
pub fn map_config_steps(
    config: &CommandConfig,
    mut prepare: impl FnMut(&Command) -> anyhow::Result<PreparedCommand>,
) -> anyhow::Result<Vec<PreparedStep>> {
    config
        .steps()
        .iter()
        .map(|step| match step {
            HookStep::Single(cmd) => Ok(PreparedStep::Single(prepare(cmd)?)),
            HookStep::Concurrent(cmds) => Ok(PreparedStep::Concurrent(
                cmds.iter().map(&mut prepare).collect::<Result<_>>()?,
            )),
        })
        .collect()
}

/// A prepared pipeline that has not yet chosen a template-error policy.
///
/// [`prepare_steps`] returns this rather than the steps themselves so the
/// choice is a method call the compiler demands: running hooks takes
/// [`validated`](Self::validated), and the one caller that must not abort takes
/// [`into_unvalidated`](Self::into_unvalidated). A new execution path can no
/// longer skip the check by forgetting a line — the same reason `ApprovedHookPlan`
/// makes hook approval unforgeable.
#[must_use]
pub struct PreparedPipeline(Vec<PreparedStep>);

impl PreparedPipeline {
    /// The steps, rejected if any template fails in a way the frozen context
    /// already decides — so a pipeline that cannot render in full never
    /// starts, in the foreground or the background.
    ///
    /// Two failures are decided now: a template that cannot parse, and one
    /// whose render fails without reading anything an earlier step can change
    /// (see [`TemplateContext::known_expansion_error`]), such as an unguarded
    /// `{{ branch }}` in a detached worktree. A failure that depends on
    /// `vars.*` or a template function surfaces when its step runs.
    pub fn validated(self, repo: &Repository) -> Result<Vec<PreparedStep>> {
        for cmd in self.0.iter().flat_map(PreparedStep::commands) {
            validate_template_syntax(&cmd.template, &cmd.template_name)?;
            if let Some(err) =
                cmd.context
                    .known_expansion_error(&cmd.template, repo, &cmd.template_name)
            {
                return Err(err.into());
            }
        }
        Ok(self.0)
    }

    /// The steps with no template check, for `wt hook show --expanded`: a
    /// listing annotates a broken template in place rather than blanking the
    /// rest of the listing.
    pub fn into_unvalidated(self) -> Vec<PreparedStep> {
        self.0
    }
}

/// Prepare hook pipeline steps, preserving serial/concurrent structure. Sole
/// producer of hook command contexts: both the paths that run hooks (foreground
/// and background) and the `wt hook show --expanded` listing come through here,
/// so a context key added here reaches both with no second edit.
///
/// Each command freezes its context and keeps its raw template; rendering
/// happens when the command runs, so `vars.*` set by an earlier step are read
/// fresh. The returned [`PreparedPipeline`] makes the caller choose what a
/// template that cannot render does.
pub fn prepare_steps(
    command_config: &CommandConfig,
    ctx: &CommandContext<'_>,
    extra_vars: &[(&str, &str)],
    hook_type: HookType,
    source: HookSource,
) -> anyhow::Result<PreparedPipeline> {
    // Built once per pipeline — build_hook_context spawns git subprocesses.
    let mut base_context = build_hook_context(ctx, extra_vars, VarScope::All)?;
    let hook_head = base_context
        .get("commit")
        .filter(|head| !head.is_empty())
        .map(str::to_owned);
    for &(key, value) in ctx.template_overrides {
        base_context.insert(key, value);
    }

    // hook_type is always available as a template variable
    base_context.insert("hook_type", hook_type.to_string());
    // `{{ args }}` is always available in hook scope. Default to an empty
    // JSON sequence (rendered via ShellArgs rehydration) so templates can
    // use `{{ args }}` unconditionally. Manual `wt hook <type>` sets it
    // through `template_overrides` above; internal invocations (merge,
    // switch, etc.) leave the default in place.
    if base_context
        .get(worktrunk::config::ALIAS_ARGS_KEY)
        .is_none()
    {
        base_context.insert(worktrunk::config::ALIAS_ARGS_KEY, "[]");
    }

    let steps = map_config_steps(command_config, |cmd| {
        // hook_name is per-command, available as a template variable
        let mut cmd_context = base_context.clone();
        if let Some(ref name) = cmd.name {
            cmd_context.insert("hook_name", name.clone());
        }

        let template_name = source.hook_label(hook_type, cmd.name.as_deref());

        Ok(PreparedCommand {
            name: cmd.name.clone(),
            template: cmd.template.clone(),
            context: cmd_context,
            hook_head: hook_head.clone(),
            template_name,
            label: source.command_label(cmd.name.as_deref()),
        })
    })?;
    Ok(PreparedPipeline(steps))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_cmd(name: Option<&str>) -> PreparedCommand {
        let label = HookSource::User.command_label(name);
        PreparedCommand {
            name: name.map(String::from),
            template: "echo test".to_string(),
            context: TemplateContext::default(),
            hook_head: None,
            template_name: label.clone(),
            label,
        }
    }

    #[test]
    fn test_command_error_hook_child_process_exited() {
        let err: anyhow::Error = WorktrunkError::ChildProcessExited {
            cancellation: None,
            code: 42,
            physical_signal: None,
        }
        .into();
        let cmd = make_cmd(Some("lint"));
        let wrapper = hook_error_wrapper(HookType::PreMerge, HookSource::User, false);
        let err = command_error(err, &cmd, &wrapper);
        let wt_err = err.downcast_ref::<WorktrunkError>().unwrap();
        assert!(matches!(wt_err, WorktrunkError::HookCommandFailed { .. }));
        // A failed hook exits 4 whatever status the hook exited with.
        assert_eq!(err.exit_status(), 4);
    }

    #[test]
    fn test_hook_spawn_failure_retains_io_error_and_exits_as_a_hook_failure() {
        let missing = worktrunk::testing::tempdir()
            .unwrap()
            .path()
            .join("missing-cwd");
        let shell = worktrunk::shell_exec::ShellConfig::get().unwrap();
        let error = worktrunk::shell_exec::Cmd::new(&shell.executable)
            .current_dir(&missing)
            .run()
            .unwrap_err();
        let cmd = make_cmd(Some("check"));
        let error = command_error(
            error.into(),
            &cmd,
            &hook_error_wrapper(HookType::PreMerge, HookSource::User, false),
        );
        assert_eq!(error.exit_status(), 4);
        assert_eq!(error.to_string(), "pre-merge user:check failed");
        let detail = format!("{error:#}");
        assert!(detail.contains("Failed to execute"));
        assert!(detail.contains(&worktrunk::path::format_path_for_display(&missing)));
        let io_error = error.root_cause().downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(io_error.kind(), std::io::ErrorKind::NotFound);
        let io_detail = io_error.to_string();
        assert_eq!(detail.matches(&io_detail).count(), 1);
        assert_eq!(
            error
                .render_diagnostic()
                .unwrap()
                .matches(&io_detail)
                .count(),
            1
        );
    }

    #[test]
    fn test_command_error_alias_child_process_exited() {
        let err: anyhow::Error = WorktrunkError::ChildProcessExited {
            cancellation: None,
            code: 1,
            physical_signal: None,
        }
        .into();
        let cmd = make_cmd(None);
        let wrapper = alias_error_wrapper("deploy".into());
        let err = command_error(err, &cmd, &wrapper);
        let wt_err = err.downcast_ref::<WorktrunkError>().unwrap();
        assert!(matches!(wt_err, WorktrunkError::AlreadyDisplayed));
    }

    #[test]
    fn test_command_error_alias_other_error() {
        let err = anyhow::anyhow!("template error");
        let cmd = make_cmd(None);
        let wrapper = alias_error_wrapper("deploy".into());
        let error = command_error(err, &cmd, &wrapper);
        assert_eq!(error.to_string(), "Failed to run alias 'deploy'");
        assert_eq!(error.root_cause().to_string(), "template error");
    }

    #[test]
    fn test_command_error_signal_wt_received_interrupts() {
        let err: anyhow::Error = WorktrunkError::ChildProcessExited {
            cancellation: Some(15),
            code: 0,
            physical_signal: None,
        }
        .into();
        let cmd = make_cmd(Some("cleanup"));
        let wrapper = hook_error_wrapper(HookType::PostCreate, HookSource::User, false);
        let err = command_error(err, &cmd, &wrapper);
        let wt_err = err.downcast_ref::<WorktrunkError>();
        assert!(matches!(
            wt_err,
            Some(WorktrunkError::Interrupted { signal: 15 })
        ));
    }
}
