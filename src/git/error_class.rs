//! What kind of failure ended a command, for callers that act on failures.
//!
//! Every failure has an [`ErrorCategory`], and an [`ErrorCode`] where a caller
//! needs to act on one specific condition. [`ErrorExt::class`] reads both from
//! an error chain: the outermost error that carries a class decides, and a chain
//! with none is [`ErrorCategory::Unclassified`].
//!
//! Typed errors get their class from an exhaustive `match`, so a new variant
//! doesn't compile until it has a category. A failure that no typed error
//! describes is raised with [`ErrorCategory::error`], whose value also serves as
//! `.context(…)` to give an existing error a class.
//!
//! wt exits with the class's status ([`ErrorClass::exit_status`]), except that
//! a program wt runs as the command itself (an alias, a custom subcommand, an
//! `--execute` program) exits with its own status, and a cancelled command
//! exits 128 + the signal. A hook's or `step for-each` command's failure is a
//! step of wt's own work, so it exits with its class's status rather than the
//! program's, which could collide with one of wt's.
//!
//! Stability: the exit statuses are documented, so a status never changes
//! meaning. Categories are a closed set, so adding one is a breaking change.
//! Codes are an open set: a code is never renamed or reused, and keeps covering
//! every failure it covered. A failure's category changes only from
//! `Unclassified`. The variant names here are independent of the error enums',
//! so renaming a `GitError` variant changes no category or code.
//!
//! [`ErrorExt::class`]: super::ErrorExt::class

use std::fmt;
use std::path::PathBuf;

use super::error::{CommandError, GitError, WorktrunkError};
use super::repository::DISCOVERY_ARGS;

/// What kind of failure ended the command. A closed set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCategory {
    /// wt refused the request as given: an argument, a name, the repository's
    /// state or the config doesn't allow it.
    InvalidInput,
    /// Project commands need approval and nobody can be asked.
    ApprovalRequired,
    /// A hook, `--execute` program, alias, custom subcommand or LLM command
    /// failed or couldn't start.
    UserCommandFailed,
    /// Git or another tool wt runs on its own account failed.
    ExternalFailed,
    /// wt exited on Ctrl-C or SIGTERM.
    Cancelled,
    /// No typed error describes this failure yet.
    Unclassified,
}

/// A specific condition a caller acts on, with the fields it needs.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorCode {
    /// A hook failed, so a caller can offer to re-run it with `wt hook`.
    HookFailed,
    /// A Git command wt ran failed.
    GitFailed,
    /// The path `wt switch` would create a worktree at is taken.
    WorktreePathOccupied { path: PathBuf },
}

impl ErrorCode {
    /// The category every failure with this code has.
    pub fn category(&self) -> ErrorCategory {
        match self {
            ErrorCode::HookFailed => ErrorCategory::UserCommandFailed,
            ErrorCode::GitFailed => ErrorCategory::ExternalFailed,
            ErrorCode::WorktreePathOccupied { .. } => ErrorCategory::InvalidInput,
        }
    }

    /// An error with `message` and this code; see [`ErrorCategory::error`].
    pub fn error(self, message: impl Into<String>) -> CategorizedError {
        CategorizedError {
            class: self.into(),
            message: message.into(),
        }
    }
}

/// The category of a failure, and its code if it has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorClass {
    pub category: ErrorCategory,
    pub code: Option<ErrorCode>,
}

impl ErrorClass {
    /// The status wt exits with for a failure of this class, as the FAQ's
    /// exit-status table documents.
    pub fn exit_status(&self) -> i32 {
        use ErrorCategory::*;
        if let Some(ErrorCode::WorktreePathOccupied { .. }) = self.code {
            return 6;
        }
        match self.category {
            Unclassified => 1,
            InvalidInput => 2,
            ApprovalRequired => 3,
            UserCommandFailed => 4,
            ExternalFailed => 5,
            // A cancelled command exits 128 + the signal that cancelled it;
            // the category doesn't hold the signal, and Ctrl-C is the usual one.
            Cancelled => 128 + super::error::SIGINT,
        }
    }
}

impl From<ErrorCategory> for ErrorClass {
    fn from(category: ErrorCategory) -> Self {
        Self {
            category,
            code: None,
        }
    }
}

impl From<ErrorCode> for ErrorClass {
    fn from(code: ErrorCode) -> Self {
        Self {
            category: code.category(),
            code: Some(code),
        }
    }
}

impl ErrorCategory {
    /// An error with `message` and this category, for a failure no typed error
    /// describes.
    ///
    /// It displays as `message` alone, so `Err(category.error(message).into())`
    /// reads like `bail!(message)`, and `.with_context(|| category.error(message))`
    /// like `.with_context(|| message)`.
    pub fn error(self, message: impl Into<String>) -> CategorizedError {
        CategorizedError {
            class: self.into(),
            message: message.into(),
        }
    }
}

/// A message with the class its raise site gives it; see [`ErrorCategory::error`].
#[derive(Debug)]
pub struct CategorizedError {
    class: ErrorClass,
    message: String,
}

impl fmt::Display for CategorizedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CategorizedError {}

impl GitError {
    pub(super) fn class(&self) -> ErrorClass {
        use ErrorCategory::*;
        match self {
            GitError::WithSwitchSuggestion { source, .. } => source.class(),
            GitError::WorktreePathOccupied { path, .. } => {
                ErrorCode::WorktreePathOccupied { path: path.clone() }.into()
            }
            GitError::DetachedHead { .. }
            | GitError::OperationInProgress { .. }
            | GitError::UnmergedPaths { .. }
            | GitError::UncommittedChanges { .. }
            | GitError::BranchAlreadyExists { .. }
            | GitError::BranchNotFound { .. }
            | GitError::InvalidBranchName { .. }
            | GitError::ReferenceNotFound { .. }
            | GitError::StaleDefaultBranch { .. }
            | GitError::UnbornDefaultBranch { .. }
            | GitError::InteractivePickerRequiresTerminal
            | GitError::PromptUnanswered
            | GitError::WorktreeMissing { .. }
            | GitError::StaleWorktreeHoldsWork { .. }
            | GitError::RemoteOnlyBranch { .. }
            | GitError::BranchOnSeveralRemotes { .. }
            | GitError::WorktreePathExists { .. }
            | GitError::BranchNamespaceConflict { .. }
            | GitError::CannotRemoveMainWorktree
            | GitError::CannotRemoveDefaultBranch { .. }
            | GitError::WorktreeLocked { .. }
            | GitError::RemovalLosesWork { .. }
            | GitError::WorktreeContainsWorktree { .. }
            | GitError::ConflictingChanges { .. }
            | GitError::NotFastForward { .. }
            | GitError::RebaseConflict { .. }
            | GitError::NotRebased { .. }
            | GitError::MergeTargetDivergedFromUpstream { .. }
            | GitError::HookCommandNotFound { .. }
            | GitError::ProjectConfigNotFound { .. }
            | GitError::WorktreeNotFound { .. }
            | GitError::WorktreeSelectorNotFound { .. }
            | GitError::WorktreeNotFoundAtPath { .. }
            | GitError::WorktreePathNotOurs { .. }
            | GitError::WorktreeHoldsRepository { .. }
            | GitError::RefCreateConflict { .. }
            | GitError::RefBaseConflict { .. }
            | GitError::BranchTracksDifferentRef { .. }
            | GitError::NoRemoteForRepo { .. } => InvalidInput.into(),
            GitError::NotInteractive => ApprovalRequired.into(),
            GitError::LlmCommandFailed { .. } => UserCommandFailed.into(),
            GitError::BranchDeletionFailed { .. }
            | GitError::WorktreeCreationFailed { .. }
            | GitError::WorktreeRemovalFailed { .. }
            | GitError::RebaseFailed { .. }
            | GitError::PushFailed { .. }
            | GitError::ParseError { .. } => ErrorCode::GitFailed.into(),
            GitError::CliApiError { .. } => ExternalFailed.into(),
            GitError::Other { .. } => Unclassified.into(),
        }
    }
}

impl WorktrunkError {
    /// `None` for a marker that defers to the error it wraps.
    fn class(&self) -> Option<ErrorClass> {
        use ErrorCategory::*;
        match self {
            WorktrunkError::HookCommandFailed { .. } => Some(ErrorCode::HookFailed.into()),
            // `Cmd::stream` runs the user's commands, including `wt step diff`'s
            // `git diff` with the user's arguments, and `ErrorExt::class`
            // decides cancellation before reading the chain, so a child status
            // or signal that reaches here is a user command's failure.
            WorktrunkError::ChildProcessExited { .. } | WorktrunkError::Interrupted { .. } => {
                Some(UserCommandFailed.into())
            }
            WorktrunkError::AlreadyDisplayed => None,
        }
    }
}

fn load_error_class(error: &crate::config::LoadError) -> ErrorClass {
    use crate::config::LoadError;
    match error {
        LoadError::File(_) | LoadError::Env { .. } | LoadError::CliOverride { .. } => {
            ErrorCategory::InvalidInput.into()
        }
        // Holds failures to read a config file as well as invalid values.
        LoadError::Validation(_) => ErrorCategory::Unclassified.into(),
    }
}

/// The class `error` carries and the status wt exits with for it, unless it
/// was cancelled, read as [`ErrorExt::class`] documents.
///
/// [`ErrorExt::class`]: super::ErrorExt::class
pub(super) fn class_and_status(error: &anyhow::Error) -> (ErrorClass, i32) {
    // `downcast_ref` reads `.context(…)` values, which `chain()` skips. A
    // context value wraps everything beneath it, so it is the outermost.
    if let Some(error) = error.downcast_ref::<CategorizedError>() {
        return (error.class.clone(), error.class.exit_status());
    }
    error
        .chain()
        .find_map(|cause| {
            let class = class_of_cause(cause)?;
            // A program wt ran as the command itself exits with its own status.
            let status = cause
                .downcast_ref::<WorktrunkError>()
                .and_then(WorktrunkError::exit_code)
                .unwrap_or_else(|| class.exit_status());
            Some((class, status))
        })
        .unwrap_or_else(|| {
            let class = ErrorClass::from(ErrorCategory::Unclassified);
            let status = class.exit_status();
            (class, status)
        })
}

/// The class one error in a chain carries, or `None` to read the next.
fn class_of_cause(cause: &(dyn std::error::Error + 'static)) -> Option<ErrorClass> {
    use ErrorCategory::*;
    if let Some(error) = cause.downcast_ref::<CategorizedError>() {
        return Some(error.class.clone());
    }
    if let Some(error) = cause.downcast_ref::<GitError>() {
        return Some(error.class());
    }
    if let Some(error) = cause.downcast_ref::<WorktrunkError>() {
        return error.class();
    }
    if let Some(error) = cause.downcast_ref::<CommandError>() {
        return Some(if error.program == "git" && error.args == DISCOVERY_ARGS {
            // Repository discovery failed: no repository here, or one git
            // can't read. Which, the exit status doesn't say.
            Unclassified.into()
        } else if error.program == "git" {
            ErrorCode::GitFailed.into()
        } else {
            ExternalFailed.into()
        });
    }
    if let Some(error) = cause.downcast_ref::<crate::config::ConfigError>() {
        return Some(match error {
            crate::config::ConfigError::Load(error) => load_error_class(error),
            crate::config::ConfigError::Parse(_) => InvalidInput.into(),
            // Reading, locking or writing the file failed.
            crate::config::ConfigError::Message(_) => Unclassified.into(),
        });
    }
    if let Some(error) = cause.downcast_ref::<crate::config::LoadError>() {
        return Some(load_error_class(error));
    }
    // A config or a template, from config or the command line, is invalid.
    if cause.is::<crate::config::ConfigParseError>()
        || cause.is::<crate::config::TemplateExpandError>()
        || cause.is::<minijinja::Error>()
    {
        return Some(InvalidInput.into());
    }
    #[cfg(feature = "cli")]
    if cause.is::<clap::Error>() {
        return Some(InvalidInput.into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HookSource;
    use crate::git::{ErrorExt, HookType, OccupiedPathRemedy, add_hook_skip_hint};
    use ErrorCategory::*;
    use anyhow::Context;

    fn uncommitted() -> GitError {
        GitError::UncommittedChanges {
            action: None,
            branch: None,
            force_hint: false,
            dirty_files: Vec::new(),
        }
    }

    fn child_exit(code: i32, cancellation: Option<i32>) -> WorktrunkError {
        WorktrunkError::ChildProcessExited {
            code,
            physical_signal: None,
            cancellation,
        }
    }

    fn command_error(program: &str) -> CommandError {
        CommandError {
            program: program.into(),
            args: vec!["status".into()],
            stderr: "fatal: oops".into(),
            stdout: String::new(),
            exit_code: Some(128),
            signal: None,
        }
    }

    fn hook_failed(error: anyhow::Error) -> anyhow::Error {
        WorktrunkError::HookCommandFailed {
            hook_type: HookType::PreMerge,
            source: HookSource::User,
            command_name: Some("lint".into()),
            template: None,
            error,
        }
        .into()
    }

    #[test]
    fn typed_errors_carry_their_class() {
        let occupied = GitError::WorktreePathOccupied {
            branch: "feature".into(),
            path: PathBuf::from("/repo.feature"),
            occupant: None,
            remedy: OccupiedPathRemedy::AddPath,
        };
        assert_eq!(
            anyhow::Error::from(occupied).class(),
            ErrorClass {
                category: InvalidInput,
                code: Some(ErrorCode::WorktreePathOccupied {
                    path: PathBuf::from("/repo.feature")
                }),
            }
        );
        assert_eq!(
            anyhow::Error::from(GitError::NotInteractive).class(),
            ApprovalRequired.into()
        );
        let other = GitError::Other {
            message: "x".into(),
        };
        assert_eq!(anyhow::Error::from(other).class(), Unclassified.into());
        let suggested = GitError::WithSwitchSuggestion {
            source: Box::new(uncommitted()),
            ctx: super::super::error::SwitchSuggestionCtx {
                extra_flags: Vec::new(),
                trailing_args: Vec::new(),
            },
        };
        assert_eq!(anyhow::Error::from(suggested).class(), InvalidInput.into());
    }

    #[test]
    fn the_outermost_classified_error_decides() {
        // Context strings carry no class, so the typed error under them decides.
        let err = anyhow::Error::from(uncommitted()).context("Failed to remove feature");
        assert_eq!(err.class(), InvalidInput.into());

        // A hook that failed because of git is a hook failure.
        let err = hook_failed(command_error("git").into());
        let hook = ErrorClass::from(ErrorCode::HookFailed);
        assert_eq!(err.class(), hook);
        assert_eq!(add_hook_skip_hint(err).class(), hook);

        let err = anyhow::Error::from(command_error("git")).context("listing worktrees");
        assert_eq!(err.class(), ErrorCode::GitFailed.into());
        // Repository discovery failing is unclassified, as for an alias.
        let discovery = CommandError {
            args: DISCOVERY_ARGS.map(String::from).to_vec(),
            ..command_error("git")
        };
        let err = anyhow::Error::from(discovery).context("Failed to switch worktree");
        assert_eq!(err.class(), Unclassified.into());
        assert_eq!(err.class().exit_status(), 1);
        assert_eq!(
            anyhow::Error::from(command_error("gh")).class(),
            ExternalFailed.into()
        );

        // Categorized context wraps the typed error beneath it.
        let err = anyhow::Error::from(child_exit(137, None))
            .context(ExternalFailed.error("Failed to run gh"));
        assert_eq!(err.class(), ExternalFailed.into());
    }

    #[test]
    fn categorized_context_reads_like_plain_context() {
        let parse = || serde_json::from_str::<u32>("x").unwrap_err();
        let categorized = Err::<(), _>(parse())
            .with_context(|| ExternalFailed.error("Failed to parse gh pr view output"))
            .unwrap_err();
        let plain = Err::<(), _>(parse())
            .context("Failed to parse gh pr view output")
            .unwrap_err();
        let lines = |err: &anyhow::Error| err.chain().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(lines(&categorized), lines(&plain));
        assert!(categorized.downcast_ref::<serde_json::Error>().is_some());
        assert_eq!(categorized.class(), ExternalFailed.into());

        let err = anyhow::Error::from(InvalidInput.error("Nothing to commit"));
        assert_eq!(err.to_string(), "Nothing to commit");
        assert_eq!(err.class(), InvalidInput.into());
        assert_eq!(
            anyhow::anyhow!("Nothing to commit").class(),
            Unclassified.into()
        );
    }

    #[test]
    fn already_displayed_defers_to_the_failure_it_wraps() {
        let err = anyhow::Error::from(uncommitted()).context(WorktrunkError::AlreadyDisplayed);
        assert_eq!(err.class(), InvalidInput.into());

        let err = anyhow::Error::from(WorktrunkError::AlreadyDisplayed);
        assert_eq!(err.class(), Unclassified.into());
    }

    #[test]
    fn already_displayed_keeps_a_shared_class() {
        let one = WorktrunkError::already_displayed(vec![uncommitted().into()]);
        assert_eq!(one.class(), InvalidInput.into());
        assert_eq!(one.exit_status(), 2);

        let several =
            WorktrunkError::already_displayed(vec![uncommitted().into(), uncommitted().into()]);
        assert_eq!(several.class(), InvalidInput.into());
        let mixed = WorktrunkError::already_displayed(vec![
            uncommitted().into(),
            command_error("git").into(),
        ]);
        assert_eq!(mixed.class(), Unclassified.into());
        assert_eq!(mixed.exit_status(), 1);
    }

    #[test]
    fn each_class_exits_with_its_status() {
        let status = |err: anyhow::Error| err.exit_status();
        assert_eq!(status(anyhow::anyhow!("Failed to resolve branch")), 1);
        assert_eq!(status(uncommitted().into()), 2);
        assert_eq!(status(GitError::NotInteractive.into()), 3);
        // A failed hook exits 4 whatever status the hook itself exited with.
        assert_eq!(status(hook_failed(child_exit(37, None).into())), 4);
        assert_eq!(status(command_error("git").into()), 5);
        assert_eq!(status(command_error("gh").into()), 5);
        let occupied = GitError::WorktreePathOccupied {
            branch: "feature".into(),
            path: PathBuf::from("/repo.feature"),
            occupant: None,
            remedy: OccupiedPathRemedy::AddPath,
        };
        assert_eq!(status(occupied.into()), 6);
        assert_eq!(ErrorClass::from(Cancelled).exit_status(), 130);

        // A program wt ran as the command itself exits with its own status,
        // under the marker too.
        let program = || anyhow::Error::from(child_exit(37, None));
        assert_eq!(status(program()), 37);
        assert_eq!(
            status(program().context(WorktrunkError::AlreadyDisplayed)),
            37
        );
        let killed = WorktrunkError::Interrupted { signal: 9 };
        assert_eq!(status(killed.into()), 137);
        // A class given above the program's failure decides instead.
        let step = program().context(UserCommandFailed.error("Failed in feature"));
        assert_eq!(status(step), 4);

        // A cancelled command exits 128 + the signal.
        assert_eq!(status(hook_failed(child_exit(0, Some(15)).into())), 143);
    }

    #[test]
    fn cancellation_comes_before_the_chain() {
        let err = hook_failed(child_exit(0, Some(2)).into());
        assert_eq!(err.class(), Cancelled.into());

        let killed = anyhow::Error::from(WorktrunkError::Interrupted { signal: 9 });
        assert_eq!(killed.class(), UserCommandFailed.into());
    }

    #[test]
    fn each_error_type_maps_to_its_category() {
        use super::super::error::RefType;
        use crate::config::{ConfigError, ConfigParseError, LoadError, TemplateExpandError};
        let parse = || {
            ConfigParseError::approvals(
                std::path::Path::new("/x/approvals.toml"),
                std::io::Error::other("expected `=`"),
            )
        };
        let env = || LoadError::Env {
            err: "invalid WORKTRUNK_LIST__FULL".into(),
            vars: Vec::new(),
        };

        let llm = GitError::LlmCommandFailed {
            command: "llm".into(),
            error: "exit code 1".into(),
            reproduction_command: None,
        };
        assert_eq!(anyhow::Error::from(llm).class(), UserCommandFailed.into());
        let parse_git = GitError::ParseError {
            message: "unexpected git output".into(),
        };
        assert_eq!(
            anyhow::Error::from(parse_git).class(),
            ErrorCode::GitFailed.into()
        );
        let cli = GitError::CliApiError {
            ref_type: RefType::Pr,
            message: "gh api failed".into(),
            stderr: String::new(),
            hint: None,
        };
        assert_eq!(anyhow::Error::from(cli).class(), ExternalFailed.into());

        // A config or template the user wrote is invalid.
        let invalid: Vec<anyhow::Error> = vec![
            parse().into(),
            ConfigError::Parse(parse()).into(),
            ConfigError::Load(env()).into(),
            env().into(),
            LoadError::CliOverride {
                err: "invalid --config-set".into(),
                overrides: Vec::new(),
            }
            .into(),
            TemplateExpandError {
                message: "undefined value".into(),
                source_line: None,
                available_vars: Vec::new(),
                suggestion: None,
            }
            .into(),
            minijinja::Error::new(minijinja::ErrorKind::UndefinedError, "x").into(),
            #[cfg(feature = "cli")]
            clap::Error::new(clap::error::ErrorKind::InvalidValue).into(),
        ];
        for err in invalid {
            assert_eq!(err.class(), InvalidInput.into(), "{err}");
        }

        // Reading, locking or writing a config file can fail for reasons
        // outside the user's input.
        let lock = ConfigError::Message("Failed to lock user config".into());
        assert_eq!(anyhow::Error::from(lock).class(), Unclassified.into());
        let read = LoadError::Validation("Failed to read user config @ ~/x: denied".into());
        assert_eq!(anyhow::Error::from(read).class(), Unclassified.into());
    }

    #[test]
    fn a_categorized_error_under_a_foreign_wrapper_keeps_its_class() {
        #[derive(Debug)]
        struct Wrapper(anyhow::Error);
        impl fmt::Display for Wrapper {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("wrapped")
            }
        }
        impl std::error::Error for Wrapper {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&*self.0)
            }
        }
        let err = anyhow::Error::from(Wrapper(InvalidInput.error("Nothing to commit").into()));
        assert_eq!(err.to_string(), "wrapped");
        assert_eq!(err.class(), InvalidInput.into());
    }
}
