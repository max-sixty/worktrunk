//! Reusable prompt utilities for interactive CLI prompts.
//!
//! End of input is not an answer. An unattended run, such as a CI job or an
//! agent, reaches a prompt with nothing on stdin, and reading that as "no"
//! would let the command do nothing and report success. Both prompts fail with
//! [`GitError::PromptUnanswered`] instead, which names `--yes`. An answer piped
//! in still counts, so the test is the read, not whether stdin is a terminal.
//!
//! An offer made beside a command's own work, such as installing shell
//! integration after `wt switch`, carries on without an answer and is offered
//! again next time.

use std::io::{self, Write};

use color_print::cformat;
use worktrunk::git::GitError;
use worktrunk::styling::{PROMPT_SYMBOL, eprint, eprintln, prompt_message};

/// Response from a `[y/N/?]` prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptResponse {
    /// User accepted (y/yes)
    Accepted,
    /// User declined (n/no/empty/other)
    Declined,
}

/// Prompt with `[y/N/?]` options. Loops on `?` to show preview.
///
/// Emits no leading blank line: the separator belongs to the narration it
/// separates from, and most prompts are the first thing their command prints
/// (`wt config shell install`, `wt config plugins claude install`, the
/// commit-generation setup offer at the top of `wt merge`), where a leading
/// blank is exactly the leading blank /writing-user-outputs forbids. A caller
/// that has already printed adds its own `eprintln!()` first — see
/// `handle_config_update` and `prompt_shell_integration`.
///
/// # Arguments
/// * `prompt_text` - The question to ask (without the `[y/N/?]` suffix)
/// * `show_preview` - Closure called when user enters `?`
///
/// # Returns
/// * `Ok(Accepted)` if user enters `y` or `yes`
/// * `Ok(Declined)` if user enters anything else (including empty)
/// * `Err` at end of input; see the module docs
///
/// # Example
/// ```ignore
/// match prompt_yes_no_preview(
///     &cformat!("Configure <bold>{tool}</>?"),
///     || {
///         eprintln!("{}", info_message("Would add:"));
///         eprintln!("{}", format_with_gutter(&preview, None));
///     },
/// )? {
///     PromptResponse::Accepted => { /* do the thing */ }
///     PromptResponse::Declined => { /* skip */ }
/// }
/// ```
pub fn prompt_yes_no_preview(
    prompt_text: &str,
    show_preview: impl Fn(),
) -> anyhow::Result<PromptResponse> {
    loop {
        eprint!(
            "{}",
            cformat!("{PROMPT_SYMBOL} {prompt_text} <bold>[y/N/?]</> ")
        );
        io::stderr().flush()?;

        match read_answer()?.trim() {
            "?" => show_preview(), // Loop back to prompt again
            answer if is_yes(answer) => return Ok(PromptResponse::Accepted),
            _ => return Ok(PromptResponse::Declined),
        }
    }
}

/// Prompt with `[y/N]` options; true when the user enters `y` or `yes`.
///
/// Like `prompt_yes_no_preview`, emits no leading blank line. The prompt is
/// one write, trailing space included: a split write lets typed input echo
/// between the pieces.
pub fn prompt_yes_no(prompt_text: &str) -> anyhow::Result<bool> {
    eprint!(
        "{} ",
        prompt_message(cformat!("{prompt_text} <bold>[y/N]</>"))
    );
    io::stderr().flush()?;

    Ok(is_yes(read_answer()?.trim()))
}

fn read_answer() -> anyhow::Result<String> {
    let mut input = String::new();
    if io::stdin().read_line(&mut input)? == 0 {
        // No newline was echoed, so end the prompt's line.
        eprintln!();
        return Err(GitError::PromptUnanswered.into());
    }
    Ok(input)
}

/// The answers every `[y/N]` prompt accepts.
fn is_yes(answer: &str) -> bool {
    answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes")
}
