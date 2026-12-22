//! Gitea CI status detection.
//!
//! Detects CI status from Gitea PRs and commit statuses using the `tea` CLI.
//! Experimental.

use serde::Deserialize;
use std::process::Output;
use worktrunk::git::remote_ref::gitea::api_status;
use worktrunk::git::{Repository, parse_owner_repo};

use super::{
    CiBranchName, CiSource, CiStatus, MAX_PRS_TO_FETCH, PrRef, PrStatus, branch_owner_repo,
    non_interactive_cmd, parse_json,
};

/// Run `tea api --include <path>` from the worktree root.
///
/// `--include` puts the HTTP status line on stderr, which is the only place the
/// status reaches us — see the [`gitea`](worktrunk::git::remote_ref::gitea)
/// module docs.
///
/// `detect_ci` has already confirmed `tea` is on PATH, so a spawn
/// failure here is an OS-level edge case — fall through to `None` (no CI status
/// for this branch) rather than logging.
fn tea_api(repo: &Repository, path: &str) -> Option<Output> {
    let repo_root = repo.current_worktree().root().ok()?;
    non_interactive_cmd("tea")
        .args(["api", "--include", path])
        .current_dir(&repo_root)
        .run()
        .ok()
}

/// Whether a `tea api` call failed rather than returning the resource.
///
/// `tea api` exits 0 for every HTTP response, so a non-zero exit means `tea`
/// itself failed, and an HTTP error arrives as a successful spawn carrying a
/// body in place of the resource, which [`api_status`] identifies. Branching on
/// the exit code alone would let that body through as data: every field of
/// [`GiteaCombinedStatus`] defaults, so a 500 would deserialize as "no
/// statuses" and paint a blank CI cell. A missing status line means the
/// response never arrived.
fn tea_api_failed(output: &Output) -> bool {
    !output.status.success() || api_status(&output.stderr).is_none_or(|status| status >= 400)
}

/// Fetch the combined CI status for a commit SHA.
///
/// Returns `Some(CiStatus::Error)` when the call fails, `None` when the commit
/// has no statuses.
fn fetch_combined_status(
    repo: &Repository,
    owner: &str,
    repo_name: &str,
    sha: &str,
) -> Option<CiStatus> {
    let path = format!("repos/{owner}/{repo_name}/commits/{sha}/status");
    let output = tea_api(repo, &path)?;
    if tea_api_failed(&output) {
        return Some(CiStatus::Error);
    }
    let combined: GiteaCombinedStatus = parse_json(&output.stdout, "tea api commit status", sha)?;
    if combined.total_count == 0 {
        return None;
    }
    parse_gitea_status_state(&combined.state)
}

/// The `pulls` list request for `detect_gitea_pr`.
///
/// `state=open` is required (the default returns all states). `head` is the
/// branch name of a same-repo branch: Forgejo 16+ filters on the head branch
/// name, and Gitea's planned filter (go-gitea/gitea#40164) reads a bare branch
/// as the base repo's. Servers without the filter ignore the unknown parameter
/// and return the first MAX_PRS_TO_FETCH open PRs. A fork branch passes `None`
/// and scans that first page: Forgejo wants the bare name and Gitea
/// `owner:branch`, and each matches nothing for the other's form. Either way
/// the caller matches the result client-side.
fn open_pulls_path(owner: &str, repo_name: &str, head: Option<&str>) -> String {
    let mut path = format!("repos/{owner}/{repo_name}/pulls?state=open&limit={MAX_PRS_TO_FETCH}");
    if let Some(head) = head {
        path.push_str("&head=");
        path.push_str(&urlencoding::encode(head));
    }
    path
}

/// Detect Gitea PR CI status for a branch.
///
/// Lists open PRs on the primary remote (filtered to the branch where the
/// server supports it), finds the one whose head branch + head owner matches,
/// then reports conflicts (`mergeable`) and the head commit's combined CI
/// status.
pub(super) fn detect_gitea_pr(
    repo: &Repository,
    branch: &CiBranchName,
    local_head: &str,
) -> Option<PrStatus> {
    // Query the primary remote (typically the upstream), then filter by the
    // branch's push owner — same pattern as github.rs, so fork PRs match.
    let primary_remote = repo.primary_remote().ok()?;
    let primary_url = repo.effective_remote_url(&primary_remote)?;
    let (query_owner, query_repo) = parse_owner_repo(&primary_url)?;
    let (branch_owner, branch_repo) = branch_owner_repo(repo, branch)?;

    let same_repo = branch_owner.eq_ignore_ascii_case(&query_owner)
        && branch_repo.eq_ignore_ascii_case(&query_repo);
    let path = open_pulls_path(
        &query_owner,
        &query_repo,
        same_repo.then_some(&*branch.name),
    );
    let output = tea_api(repo, &path)?;
    if tea_api_failed(&output) {
        return Some(PrStatus::error());
    }

    let prs: Vec<GiteaPr> = parse_json(&output.stdout, "tea api pulls", &branch.full_name)?;

    // Match by head branch + head owner. Missing owner → potential match,
    // mirroring github.rs.
    let pr = prs.iter().find(|pr| {
        pr.head.ref_name == branch.name
            && pr
                .head
                .repo
                .as_ref()
                .map(|r| r.owner.login.eq_ignore_ascii_case(&branch_owner))
                .unwrap_or(true)
    })?;

    let base_status = fetch_combined_status(
        repo,
        &query_owner,
        &query_repo,
        pr.head.sha.as_deref().unwrap_or(local_head),
    )
    .unwrap_or(CiStatus::NoCI);
    // `mergeable` is computed asynchronously by Gitea — a freshly-opened PR
    // can briefly report `Some(false)` until the check completes (self-
    // corrects when the cache expires).
    let ci_status = if pr.mergeable == Some(false) {
        CiStatus::Conflicts
    } else {
        base_status
    };

    let is_stale = pr
        .head
        .sha
        .as_deref()
        .map(|sha| sha != local_head)
        .unwrap_or(false);

    Some(PrStatus {
        ci_status,
        source: CiSource::PullRequest,
        is_stale,
        is_priming: false,
        url: Some(pr.html_url.clone()),
        number: pr.number.map(PrRef::pr),
        review_state: None,
        title: pr.title.clone(),
        body: pr.body.clone(),
        author: None,
        comment_count: pr.comment_count(),
        updated_at: None,
    })
}

/// Detect Gitea CI status for a branch's HEAD commit (fallback when no PR).
///
/// Queries the combined commit status of `local_head` directly, so the result
/// is never stale.
pub(super) fn detect_gitea_commit_status(
    repo: &Repository,
    branch: &CiBranchName,
    local_head: &str,
) -> Option<PrStatus> {
    if !branch.head_on_remote(repo, local_head) {
        return None;
    }
    let (owner, repo_name) = branch_owner_repo(repo, branch)?;
    let ci_status = fetch_combined_status(repo, &owner, &repo_name, local_head)?;
    Some(PrStatus {
        ci_status,
        source: CiSource::Branch,
        is_stale: false,
        is_priming: false,
        url: None,
        number: None,
        review_state: None,
        title: None,
        body: None,
        author: None,
        comment_count: None,
        updated_at: None,
    })
}

/// Map a Gitea combined-status `state` to [`CiStatus`].
///
/// Gitea collapses the per-commit statuses into one combined value — in
/// practice `success` / `pending` / `failure` (a status-less commit reports
/// `pending`, which the caller already excludes via `total_count == 0`).
/// `error` and `warning` are per-status values handled defensively in case a
/// Gitea version surfaces them here; unknown values map to `None`.
fn parse_gitea_status_state(state: &str) -> Option<CiStatus> {
    match state {
        "success" => Some(CiStatus::Passed),
        "pending" => Some(CiStatus::Running),
        "failure" | "error" | "warning" => Some(CiStatus::Failed),
        _ => None,
    }
}

/// Combined commit status from `GET /repos/{owner}/{repo}/commits/{ref}/status`.
#[derive(Debug, Deserialize)]
struct GiteaCombinedStatus {
    #[serde(default)]
    state: String,
    #[serde(default)]
    total_count: u32,
}

/// A pull request from `GET /repos/{owner}/{repo}/pulls`.
#[derive(Debug, Deserialize)]
struct GiteaPr {
    #[serde(default)]
    number: Option<u64>,
    #[serde(default)]
    mergeable: Option<bool>,
    html_url: String,
    head: GiteaPrBranch,
    /// PR title; shown in the picker's `pr` preview pane. Rides this call.
    #[serde(default)]
    title: Option<String>,
    /// PR description; rendered as markdown in the `pr` preview pane.
    #[serde(default)]
    body: Option<String>,
    /// Comment count. Gitea's PR object carries it directly, so the `comments`
    /// line in the `pr` pane rides this call with no extra round-trip.
    #[serde(default)]
    comments: Option<u32>,
}

impl GiteaPr {
    /// Comment count for [`PrStatus::comment_count`], zero flattened to `None`
    /// so a PR with no comments shows nothing in the `pr` pane.
    fn comment_count(&self) -> Option<u32> {
        self.comments.filter(|&n| n > 0)
    }
}

#[derive(Debug, Deserialize)]
struct GiteaPrBranch {
    #[serde(rename = "ref", default)]
    ref_name: String,
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    repo: Option<GiteaPrRepo>,
}

#[derive(Debug, Deserialize)]
struct GiteaPrRepo {
    owner: GiteaOwner,
}

#[derive(Debug, Deserialize)]
struct GiteaOwner {
    login: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use worktrunk::testing::TestRepo;

    #[test]
    fn test_gitea_pr_comment_count() {
        let pr = |comments: Option<u32>| GiteaPr {
            number: Some(1),
            mergeable: None,
            html_url: String::new(),
            head: GiteaPrBranch {
                ref_name: String::new(),
                sha: None,
                repo: None,
            },
            title: None,
            body: None,
            comments,
        };

        // Zero (or a missing count) flattens to None; a positive count carries through.
        assert_eq!(pr(Some(0)).comment_count(), None);
        assert_eq!(pr(None).comment_count(), None);
        assert_eq!(pr(Some(2)).comment_count(), Some(2));
    }

    /// The status line, not the exit code or the body, says whether an exit-0
    /// `tea api` call failed.
    #[test]
    fn test_tea_api_failed_reads_the_http_status() {
        // `ExitStatus::default()` is success on every platform, so these all
        // exercise the exit-0 path — the one the exit code can't classify.
        let response = |status: &str, stdout: &str| Output {
            status: Default::default(),
            stdout: stdout.as_bytes().to_vec(),
            stderr: format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\r\n")
                .into_bytes(),
        };
        let failed = |status: &str, stdout: &str| tea_api_failed(&response(status, stdout));

        // 2xx is the resource, whatever it holds.
        assert!(!failed("200 OK", "[]"));
        assert!(!failed("200 OK", r#"{"message":"nope"}"#));

        assert!(failed("500 Internal Server Error", r#"{"message":""}"#));
        assert!(failed("429 Too Many Requests", "{}"));
        assert!(failed("404 Not Found", r#"{"message":"does not exist"}"#));

        // No status line: the response never arrived.
        assert!(tea_api_failed(&Output {
            status: Default::default(),
            stdout: b"[]".to_vec(),
            stderr: Vec::new(),
        }));
    }

    #[test]
    fn test_open_pulls_path() {
        assert_eq!(
            open_pulls_path("owner", "repo", None),
            "repos/owner/repo/pulls?state=open&limit=20"
        );
        // A slash or `&` in the branch name stays inside the `head` value.
        assert_eq!(
            open_pulls_path("owner", "repo", Some("feat/a&b")),
            "repos/owner/repo/pulls?state=open&limit=20&head=feat%2Fa%26b"
        );
    }

    #[test]
    fn test_parse_gitea_status_state() {
        assert_eq!(parse_gitea_status_state("success"), Some(CiStatus::Passed));
        assert_eq!(parse_gitea_status_state("pending"), Some(CiStatus::Running));
        assert_eq!(parse_gitea_status_state("failure"), Some(CiStatus::Failed));
        assert_eq!(parse_gitea_status_state("error"), Some(CiStatus::Failed));
        assert_eq!(parse_gitea_status_state("warning"), Some(CiStatus::Failed));
        assert_eq!(parse_gitea_status_state(""), None);
        assert_eq!(parse_gitea_status_state("bogus"), None);
    }

    /// Local branches walk the push-destination chain; with no explicit
    /// pushRemote and no tracking, the primary remote is the fallback.
    /// Asserts directly against the shared resolver so coverage doesn't
    /// depend on the spawn-based `tea --version` probe in the integration
    /// tests.
    #[test]
    fn test_branch_owner_repo_local_uses_primary_remote() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&[
            "remote",
            "add",
            "origin",
            "https://gitea.example.com/owner/test-repo.git",
        ]);
        let repo = Repository::at(test.root_path()).unwrap();

        // Use a name that doesn't exist locally — `push_remote_url` returns
        // None for it, so we land on the primary-remote fallback.
        let branch = CiBranchName {
            full_name: "ghost-local".to_string(),
            remote: None,
            name: "ghost-local".to_string(),
            local: None,
        };
        assert_eq!(
            branch_owner_repo(&repo, &branch),
            Some(("owner".to_string(), "test-repo".to_string()))
        );
    }

    /// A branch whose remote has no URL (e.g., a stale ref to a deleted
    /// remote) propagates `None` through `branch_remote_url`.
    #[test]
    fn test_branch_owner_repo_returns_none_when_remote_missing() {
        let test = TestRepo::with_initial_commit();
        let repo = Repository::at(test.root_path()).unwrap();

        let branch = CiBranchName {
            full_name: "ghost/feature".to_string(),
            remote: Some("ghost".to_string()),
            name: "feature".to_string(),
            local: None,
        };
        assert_eq!(branch_owner_repo(&repo, &branch), None);
    }

    /// Remote-branch refs read from `branch.remote`'s effective URL. In a
    /// mixed-remote repo, this must pick the branch's remote, not the
    /// primary one.
    #[test]
    fn test_branch_owner_repo_remote_uses_branch_remote() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&[
            "remote",
            "add",
            "origin",
            "https://gitea.example.com/owner/test-repo.git",
        ]);
        test.run_git(&[
            "remote",
            "add",
            "fork",
            "https://gitea.example.com/forkowner/test-repo.git",
        ]);
        let repo = Repository::at(test.root_path()).unwrap();

        let branch = CiBranchName {
            full_name: "fork/feature".to_string(),
            remote: Some("fork".to_string()),
            name: "feature".to_string(),
            local: None,
        };
        assert_eq!(
            branch_owner_repo(&repo, &branch),
            Some(("forkowner".to_string(), "test-repo".to_string()))
        );
    }

    /// A Forgejo / non-canonically-named Gitea host (e.g. `codeberg.org`)
    /// must still resolve through `branch_owner_repo` — the platform comes
    /// from explicit `forge.platform` config, so the host heuristic
    /// (`is_gitea` substring check) is not used here. Re-introducing such a
    /// filter would silently drop CI status for legitimate Forgejo users
    /// (see `branch_owner_repo` in `ci_status/mod.rs`).
    #[test]
    fn test_branch_owner_repo_resolves_non_canonical_gitea_host() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&[
            "remote",
            "add",
            "origin",
            "https://codeberg.org/owner/test-repo.git",
        ]);
        let repo = Repository::at(test.root_path()).unwrap();

        let branch = CiBranchName {
            full_name: "ghost-local".to_string(),
            remote: None,
            name: "ghost-local".to_string(),
            local: None,
        };
        assert_eq!(
            branch_owner_repo(&repo, &branch),
            Some(("owner".to_string(), "test-repo".to_string()))
        );
    }
}
