//! GitHub PR backend using the `gh` CLI.

use anyhow::Context;
use serde::Deserialize;

use super::{
    CliApiRequest, PlatformData, RemoteRefInfo, cli_api_error, cli_config_value,
    github_pull_url_repo, host_remote_url, run_cli_api,
};
use crate::git::{ErrorCategory, ForgeKind, Repository};
use crate::shell_exec::Cmd;

/// The `gh pr view --json` fields [`fetch_pr_info`] reads.
const PR_VIEW_FIELDS: &str = "title,author,state,isDraft,headRefName,headRepository,headRepositoryOwner,isCrossRepository,url";

/// JSON from `gh pr view --json` with [`PR_VIEW_FIELDS`].
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPrView {
    title: String,
    author: GhLogin,
    /// `OPEN`, `CLOSED`, or `MERGED`.
    state: String,
    is_draft: bool,
    head_ref_name: String,
    /// `null` once the fork the PR came from is deleted.
    head_repository: Option<GhRepoName>,
    head_repository_owner: Option<GhLogin>,
    is_cross_repository: bool,
    url: String,
}

#[derive(Debug, Deserialize)]
struct GhLogin {
    login: String,
}

#[derive(Debug, Deserialize)]
struct GhRepoName {
    name: String,
}

/// Fetch PR information with `gh pr view`.
///
/// `gh` picks the repository and its host: the one a `/pull/N` URL names when
/// the user passed one, else the `gh repo set-default` repository, else the git
/// remotes, with SSH host aliases resolved through the user's SSH config.
pub(super) fn fetch_pr_info(
    pr_number: u32,
    repo: &Repository,
    pr_url: Option<&str>,
) -> anyhow::Result<RemoteRefInfo> {
    let repo_root = repo.repo_path()?;
    let number = pr_number.to_string();
    let selector = pr_url.unwrap_or(&number);

    let output = run_cli_api(CliApiRequest {
        tool: "gh",
        args: &["pr", "view", selector, "--json", PR_VIEW_FIELDS],
        repo_root,
        prompt_env: ("GH_PROMPT_DISABLED", "1"),
        install_hint: "GitHub CLI (gh) not installed; install from https://cli.github.com/",
        run_context: "Failed to run gh pr view",
    })?;

    if !output.status.success() {
        return Err(cli_api_error(
            ForgeKind::GitHub.ref_type(),
            format!("gh pr view failed for PR #{pr_number}"),
            &output,
            None,
        ));
    }

    let pr: GhPrView = serde_json::from_slice(&output.stdout).with_context(|| {
        ErrorCategory::ExternalFailed.error(format!(
            "Failed to parse gh pr view output for PR #{pr_number}. \
                 This may indicate a GitHub CLI change."
        ))
    })?;

    if pr.head_ref_name.is_empty() {
        return Err(ErrorCategory::InvalidInput
            .error(format!(
                "PR #{pr_number} has empty branch name; the PR may be in an invalid state"
            ))
            .into());
    }

    let (Some(head_repo), Some(head_owner)) = (pr.head_repository, pr.head_repository_owner) else {
        return Err(ErrorCategory::InvalidInput
            .error(format!(
                "PR #{pr_number} source repository was deleted. \
             The fork that this PR was opened from no longer exists, \
             so the branch cannot be checked out."
            ))
            .into());
    };

    // The PR URL names the base repository: `https://<host>/<owner>/<repo>/pull/<N>`.
    let (host, base_owner, base_repo) = github_pull_url_repo(&pr.url)
        .with_context(|| format!("Failed to parse PR URL from gh: {}", pr.url))?;

    let fork_push_url = pr
        .is_cross_repository
        .then(|| fork_remote_url(&host, &head_owner.login, &head_repo.name));

    Ok(RemoteRefInfo {
        number: pr_number,
        title: pr.title,
        author: pr.author.login,
        state: pr.state.to_ascii_lowercase(),
        draft: pr.is_draft,
        source_branch: pr.head_ref_name,
        is_cross_repo: pr.is_cross_repository,
        url: pr.url,
        fork_push_url,
        platform_data: PlatformData::GitHub {
            host,
            head_owner: head_owner.login,
            base_owner,
            base_repo,
        },
    })
}

/// Get the git protocol preference from `gh` (GitHub CLI).
fn use_ssh_protocol(host: &str) -> bool {
    cli_config_value("gh", &["git_protocol", "--host", host]).as_deref() == Some("ssh")
}

/// Enterprise host to pass as `gh api --hostname`, when gh is logged in there.
///
/// `github.com` is the no-flag default once more than one host is logged in,
/// so naming it would only repeat that path. No login reads as `None`, which
/// leaves gh's default host.
pub fn authed_enterprise_host(host: &str) -> Option<String> {
    if host.eq_ignore_ascii_case("github.com") || !is_authed_for(host) {
        None
    } else {
        Some(host.to_string())
    }
}

/// Whether `gh` has an authentication token configured for `host`.
///
/// `gh auth token --hostname <host>` reads from `~/.config/gh/hosts.yml`, the
/// OS keyring, and the token environment variables — no network. `gh` applies
/// `GH_ENTERPRISE_TOKEN` to every host but github.com, so with it set this
/// answers `true` for any such host. Returns `false` if `gh` is not installed.
pub fn is_authed_for(host: &str) -> bool {
    Cmd::new("gh")
        .args(["auth", "token", "--hostname", host])
        .env("GH_PROMPT_DISABLED", "1")
        .sensitive_output()
        .run()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Construct the remote URL for a fork repository.
pub fn fork_remote_url(host: &str, owner: &str, repo: &str) -> String {
    host_remote_url(host, owner, repo, use_ssh_protocol(host))
}
