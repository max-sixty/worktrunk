//! Diff, history, and commit operations for Repository.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, bail};
use dashmap::mapref::entry::Entry;

use crate::git::merge_tree_probe::MergeTreeOutcome;
use crate::git::{CommandError, PlumbingDiff};
use crate::shell_exec::Cmd;

use super::working_tree::{TempIndex, WorkingTree, path_to_logging_context};
use super::{DiffStats, LineDiff, Repository};

enum DiffSource<'a> {
    /// Git runs at `path`. A `worktree_local` diff reads a worktree `wt`
    /// resolved, so it scrubs inherited Git discovery variables the way
    /// [`WorkingTree::run_command`] does; a repo-level diff keeps them.
    Repository {
        repo: &'a Repository,
        path: PathBuf,
        worktree_local: bool,
    },
    TempIndex(&'a TempIndex),
}

enum DiffSides {
    /// A tree-ish against the worktree's files, seen through the source's index.
    WorkingTree(String),
    /// A tree-ish against the source's index.
    Staged(String),
    /// One tree-ish against another.
    Commits(String, String),
}

/// A fully specified diff that `wt` captures to parse, render, cache, or send
/// to an LLM.
///
/// Captures run git's plumbing (`diff-index`, `diff-tree`), which ignores
/// `diff.external`, `diff.relative`, `color.ui=always`, and the prefix
/// settings. Captures restore the `git diff` defaults plumbing lacks: rename
/// detection, textconv filters, and hiding intent-to-add entries from a staged
/// diff. They also override `submodule.<name>.ignore`, which plumbing still
/// honors and which would hide a submodule bump. Plumbing's default output is
/// the raw format, so every capture names the format it wants (`--patch`,
/// `--stat`).
///
/// A diff prepared from a [`TempIndex`] borrows it, so every read — a stat,
/// then a patch — observes the same index state.
#[must_use]
pub struct PreparedDiff<'a> {
    source: DiffSource<'a>,
    sides: DiffSides,
}

impl<'a> PreparedDiff<'a> {
    fn new(repo: &'a Repository, path: PathBuf, worktree_local: bool, sides: DiffSides) -> Self {
        Self {
            source: DiffSource::Repository {
                repo,
                path,
                worktree_local,
            },
            sides,
        }
    }

    fn command(&self, args: &[String]) -> Cmd {
        match &self.source {
            DiffSource::Repository {
                repo,
                path,
                worktree_local,
            } => {
                let cmd = Cmd::new("git")
                    .args(args.iter().cloned())
                    .current_dir(path)
                    .context(path_to_logging_context(path));
                let cmd = if *worktree_local {
                    cmd.scrub_git_discovery_env()
                } else {
                    cmd
                };
                repo.with_object_store_env(cmd)
            }
            DiffSource::TempIndex(index) => index.command(args.iter().cloned()),
        }
    }

    fn run(&self, args: &[String]) -> anyhow::Result<String> {
        let output = self
            .command(args)
            .run()
            .with_context(|| format!("Failed to execute: git {}", args.join(" ")))?;
        if !output.status.success() {
            return Err(CommandError::from_failed_output("git", args, &output).into());
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn revisions(&self) -> Vec<String> {
        match &self.sides {
            DiffSides::WorkingTree(base) | DiffSides::Staged(base) => vec![base.clone()],
            DiffSides::Commits(from, to) => vec![from.clone(), to.clone()],
        }
    }

    /// Capture one plumbing diff invocation with `options` placed before the
    /// revisions.
    ///
    /// Revisions sit between `--end-of-options`, so a ref beginning with `-`
    /// stays a revision, and `--`, so a path sharing a ref's name can't make
    /// the argument ambiguous.
    pub fn capture(
        &self,
        options: impl IntoIterator<Item = impl Into<String>>,
    ) -> anyhow::Result<String> {
        let command = match &self.sides {
            DiffSides::WorkingTree(_) => PlumbingDiff::Index.args(&[]),
            DiffSides::Staged(_) => {
                PlumbingDiff::Index.args(&["--cached", "--ita-invisible-in-index"])
            }
            DiffSides::Commits(..) => PlumbingDiff::Tree.args(&["-r"]),
        };
        let mut args = vec!["--no-optional-locks".to_string()];
        args.extend(command.into_iter().map(String::from));
        args.extend(["--find-renames".into(), "--textconv".into()]);
        args.extend(options.into_iter().map(Into::into));
        args.push("--end-of-options".into());
        args.extend(self.revisions());
        args.push("--".into());
        self.run(&args)
    }

    /// Summarize the diff for display, like `["3 files", "+45", "-12"]`.
    ///
    /// Empty when the diff fails or has no changes.
    pub fn stats_summary(&self) -> Vec<String> {
        self.capture(["--shortstat"])
            .map(|output| DiffStats::from_shortstat(&output).format_summary())
            .unwrap_or_default()
    }

    /// Capture a stat header followed by the colored patch.
    ///
    /// Returns `None` when the stat is empty, avoiding the second git command.
    pub fn capture_stat_and_patch(&self, width: usize) -> anyhow::Result<Option<String>> {
        let stat = self.capture([
            "--stat".to_string(),
            "--color=always".to_string(),
            format!("--stat-width={width}"),
        ])?;
        if stat.trim().is_empty() {
            return Ok(None);
        }

        let patch = self.capture(["--patch", "--color=always"])?;
        Ok(Some(format!("{stat}{patch}")))
    }
}

impl Repository {
    /// Prepare an immutable diff from one tree-ish to another in this
    /// repository's context.
    ///
    /// For `git diff A...B`, pass the merge base as `from`: `diff-tree` reads
    /// a literal `A...B` as no revisions, and its `--merge-base` fails when
    /// there are several merge bases.
    pub fn prepare_diff(&self, from: impl Into<String>, to: impl Into<String>) -> PreparedDiff<'_> {
        PreparedDiff::new(
            self,
            self.discovery_path().to_path_buf(),
            false,
            DiffSides::Commits(from.into(), to.into()),
        )
    }
}

impl<'repo> WorkingTree<'repo> {
    /// Prepare a diff from `base` to this worktree's tracked index and files.
    pub fn prepare_diff(&self, base: impl Into<String>) -> PreparedDiff<'repo> {
        PreparedDiff::new(
            self.repo,
            self.path.clone(),
            true,
            DiffSides::WorkingTree(base.into()),
        )
    }

    /// A temporary copy of this worktree's index with untracked files
    /// registered, so a diff prepared from it includes them without changing
    /// the real index.
    pub fn temp_index_with_untracked(&self) -> anyhow::Result<TempIndex> {
        let index = self.temp_index()?;
        index.register_untracked()?;
        Ok(index)
    }

    /// Prepare a diff from one tree-ish to another, resolved in this worktree
    /// so that `HEAD` names this worktree's HEAD.
    pub fn prepare_commit_diff(
        &self,
        from: impl Into<String>,
        to: impl Into<String>,
    ) -> PreparedDiff<'repo> {
        PreparedDiff::new(
            self.repo,
            self.path.clone(),
            true,
            DiffSides::Commits(from.into(), to.into()),
        )
    }

    /// Prepare a diff from `base` to this worktree's staged changes.
    ///
    /// For the changes a commit would record, `base` is [`Self::index_base`].
    pub fn prepare_staged_diff(&self, base: impl Into<String>) -> PreparedDiff<'repo> {
        PreparedDiff::new(
            self.repo,
            self.path.clone(),
            true,
            DiffSides::Staged(base.into()),
        )
    }
}

impl TempIndex {
    /// Prepare a diff from `base` to the worktree's files, seen through this
    /// index.
    pub fn prepare_diff(&self, base: impl Into<String>) -> PreparedDiff<'_> {
        PreparedDiff {
            source: DiffSource::TempIndex(self),
            sides: DiffSides::WorkingTree(base.into()),
        }
    }

    /// Prepare a diff from `base` to what this index has staged.
    pub fn prepare_staged_diff(&self, base: impl Into<String>) -> PreparedDiff<'_> {
        PreparedDiff {
            source: DiffSource::TempIndex(self),
            sides: DiffSides::Staged(base.into()),
        }
    }

    /// Stream porcelain `git diff <base> <extra_args>` from the worktree's
    /// files, seen through this index.
    ///
    /// Porcelain, unlike [`PreparedDiff`]: `wt step diff` hands the user git's
    /// own view, so git owns paging, coloring, and the caller's arguments.
    pub fn stream_diff(&self, base: &str, extra_args: &[String]) -> anyhow::Result<()> {
        let mut args = vec!["diff".to_string(), base.to_string()];
        args.extend_from_slice(extra_args);
        self.command(args).stream()
    }
}

impl<'repo> WorkingTree<'repo> {
    /// Get recent commit subjects for style reference.
    ///
    /// Returns up to `count` commit subjects (first line of message), excluding merges.
    /// If `start_ref` is provided, gets commits starting from that ref.
    /// Returns `None` if no commits are found or the command fails.
    ///
    /// Lives on the worktree, not the repository: without `start_ref` this
    /// walks back from HEAD, and HEAD is per-worktree. Asking the repository
    /// would answer for whichever worktree it was discovered from — the
    /// invoking one, which is the wrong branch's history whenever the command
    /// acts on another worktree (`wt step commit --branch <b>`).
    pub fn recent_commit_subjects(
        &self,
        start_ref: Option<&str>,
        count: usize,
    ) -> Option<Vec<String>> {
        let count_str = count.to_string();
        let mut args = vec![
            "log",
            "--pretty=format:%s",
            "--no-show-signature",
            "-n",
            &count_str,
            "--no-merges",
        ];
        if let Some(ref_name) = start_ref {
            args.push("--end-of-options");
            args.push(ref_name);
        }
        self.run_command(&args).ok().and_then(|output| {
            if output.trim().is_empty() {
                None
            } else {
                Some(output.lines().map(String::from).collect())
            }
        })
    }
}

/// Subject and body for one commit in a range.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CommitMessageDetail {
    /// Commit subject from git's `%s` pretty format.
    pub subject: String,
    /// Commit body from git's `%b` pretty format, including trailer-like lines.
    pub body: String,
}

fn parse_commit_message_details_output(output: &str) -> anyhow::Result<Vec<CommitMessageDetail>> {
    if output.is_empty() {
        return Ok(Vec::new());
    }

    let parts = output.split('\0').collect::<Vec<_>>();
    if parts.len() % 2 != 0 {
        bail!(
            "Malformed git log output: expected NUL-separated subject/body pairs, got {} field(s)",
            parts.len()
        );
    }

    Ok(parts
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| CommitMessageDetail {
            subject: pair[0].to_string(),
            body: pair[1].to_string(),
        })
        .collect())
}

impl Repository {
    /// Count commits between base and head.
    pub fn count_commits(&self, base: &str, head: &str) -> anyhow::Result<usize> {
        // Limit concurrent rev-list operations to reduce mmap thrash on commit-graph
        let _guard = super::super::HEAVY_OPS_SEMAPHORE.acquire();

        let range = format!("{}..{}", base, head);
        let stdout = self.run_command(&["rev-list", "--count", "--end-of-options", &range])?;

        stdout
            .trim()
            .parse()
            .context("Failed to parse commit count")
    }

    /// Get files changed between base and head, as repository-root-relative
    /// raw path bytes.
    ///
    /// `diff-tree` detects no renames, so a moved file lists both its old and
    /// new path — what overlap detection needs (e.g., detecting conflicts when
    /// a file is renamed in one branch but has uncommitted changes under the
    /// old name).
    pub fn changed_files(&self, base: &str, head: &str) -> anyhow::Result<Vec<Vec<u8>>> {
        let args = PlumbingDiff::Tree.args(&[
            "-r",
            "--name-only",
            "-z",
            "--end-of-options",
            base,
            head,
            "--",
        ]);
        Ok(self
            .run_command_bytes(&args)?
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    }

    /// Get short SHA, commit timestamp and subject for multiple commits in a
    /// single git command.
    ///
    /// Returns a map from full commit SHA to `(short_sha, timestamp, subject)`.
    /// `%h` is the abbreviated SHA — same machinery as `git rev-parse --short`,
    /// so it honors `core.abbrev` and auto-extends for ambiguous prefixes.
    /// Uses NUL separators between fields so subjects containing spaces or
    /// other whitespace parse unambiguously. `%s` is the subject line only, so
    /// no multi-line handling is needed.
    ///
    /// **Primes the commit→tree cache.** The format also reads `%T` (the
    /// commit's tree SHA) and stores it in the in-memory `commit_tree` cache
    /// that `commit_to_tree_sha` reads. git resolves the commit object
    /// to read `%ct` anyway, so the tree SHA rides along for free in the same
    /// round trip — turning the `wt list` per-row `CommittedTreesMatch` /
    /// `WouldMergeAdd` tree lookups (every item head + the default-branch tip
    /// are in this batch) from one `rev-parse <sha>^{tree}` fork each into
    /// memory hits. The mapping is content-addressed (a commit's tree is
    /// immutable), so priming it from the authoritative batch is never stale.
    ///
    /// **Missing objects are omitted, not fatal.** `--ignore-missing` keeps
    /// one unreadable SHA (a worktree whose HEAD names an absent object, or
    /// the null OID of an unborn branch) from failing the whole batch, so the
    /// readable commits still get their details. A requested SHA absent from
    /// the returned map is one git couldn't read; callers that show details
    /// should say so rather than leave its cells empty without explanation.
    pub fn commit_details_many(
        &self,
        commits: &[&str],
    ) -> anyhow::Result<HashMap<String, (String, i64, String)>> {
        if commits.is_empty() {
            return Ok(HashMap::new());
        }

        // --no-walk shows exactly the named commits without DAG walking.
        // --ignore-missing drops SHAs naming absent objects instead of
        // refusing the batch.
        // --no-show-signature suppresses GPG verification output that otherwise
        // contaminates stdout when log.showSignature is set.
        // %T (tree SHA) rides along to prime the commit→tree cache; it's placed
        // before %s so the variable-length subject stays the final field.
        let mut args = vec![
            "log",
            "--no-walk",
            "--no-show-signature",
            "--ignore-missing",
            "--format=%H%x00%h%x00%ct%x00%T%x00%s",
        ];
        args.extend(commits);

        let stdout = self.run_command(&args)?;

        let mut result = HashMap::with_capacity(commits.len());
        for line in stdout.lines() {
            let mut parts = line.splitn(5, '\0');
            let (Some(sha), Some(short_sha), Some(timestamp_str), Some(tree_sha), Some(subject)) = (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ) else {
                bail!(
                    "Malformed git log output: expected '<sha>\\0<short>\\0<ts>\\0<tree>\\0<subject>', got {line:?}"
                );
            };
            let timestamp: i64 = timestamp_str
                .parse()
                .with_context(|| format!("Failed to parse timestamp {timestamp_str:?}"))?;
            // Prime the content-addressed commit→tree cache (get-or-insert; a
            // concurrent resolver's entry wins, both are authoritative).
            self.cache
                .commit_tree
                .entry(sha.to_string())
                .or_insert_with(|| tree_sha.to_string());
            result.insert(
                sha.to_string(),
                (short_sha.to_owned(), timestamp, subject.to_owned()),
            );
        }

        Ok(result)
    }

    /// Get commit subjects and bodies from a range.
    pub fn commit_message_details(&self, range: &str) -> anyhow::Result<Vec<CommitMessageDetail>> {
        // Git pretty-format placeholders:
        // - `%s`: subject
        // - `%x00`: literal NUL delimiter
        // - `%b`: body as Git reports it; trailer-like lines remain part of this text
        let output = self.run_command(&[
            "log",
            "-z",
            "--no-show-signature",
            "--pretty=format:%s%x00%b",
            "--end-of-options",
            range,
        ])?;
        parse_commit_message_details_output(&output)
    }

    /// Get the merge base between two commits.
    ///
    /// Returns `Ok(Some(sha))` if a merge base exists, `Ok(None)` for orphan branches
    /// with no common ancestor (git exit code 1), or `Err` for invalid refs.
    ///
    /// Results are cached in the shared repo cache to avoid redundant git commands
    /// when multiple tasks need the same merge-base (e.g., parallel `wt list` tasks).
    /// Inputs are resolved to commit SHAs (the resolver short-circuits on
    /// hex-shaped inputs and otherwise spawns `git rev-parse`) before keying
    /// the cache, so equivalent forms (e.g., `"main"` vs the SHA `main` points
    /// to) hit the same entry. The key is also order-normalized since
    /// merge-base is symmetric: `merge-base(A, B) == merge-base(B, A)`.
    pub fn merge_base(&self, commit1: &str, commit2: &str) -> anyhow::Result<Option<String>> {
        // Resolve to SHAs so different forms of the same commit dedupe in the cache.
        // `resolve_to_commit_sha` is a no-op for inputs that already look like SHAs.
        let sha1 = self.resolve_to_commit_sha(commit1)?;
        let sha2 = self.resolve_to_commit_sha(commit2)?;
        self.merge_base_by_sha(&sha1, &sha2)
    }

    /// SHA-keyed variant of [`Self::merge_base`].
    ///
    /// Inputs are commit SHAs, so no ref names are resolved; cache key is `(min(sha1, sha2), max(sha1, sha2))`.
    ///
    /// In-memory front over a persistent disk back
    /// (`merge-base/{min}-{max}.json`): the `DashMap` dedups within one
    /// process, the disk cache serves re-runs without re-forking. The
    /// `wt list` orphan check calls this once per row
    /// even when the ahead/behind counts are themselves cache-warm, so on a
    /// repo with many branches the disk back turns that per-row
    /// `git merge-base` fork into a file read. Content-addressed, never
    /// stale. The `sha1 == sha2` short-circuit (a commit is its own
    /// merge-base) skips both git and the cache for items sitting exactly at
    /// the base tip — the common "freshly branched" case.
    pub fn merge_base_by_sha(&self, sha1: &str, sha2: &str) -> anyhow::Result<Option<String>> {
        if sha1 == sha2 {
            return Ok(Some(sha1.to_string()));
        }

        // Normalize key order since merge-base is symmetric.
        let key = if sha1 <= sha2 {
            (sha1.to_string(), sha2.to_string())
        } else {
            (sha2.to_string(), sha1.to_string())
        };

        match self.cache.merge_base.entry(key) {
            Entry::Occupied(e) => Ok(e.get().clone()),
            Entry::Vacant(e) => {
                // Disk back: a prior run's result, served without forking git.
                if let Some(cached) = super::sha_cache::merge_base(self, sha1, sha2) {
                    return Ok(e.insert(cached).clone());
                }

                // Exit codes: 0 = found, 1 = no common ancestor, 128+ = invalid ref
                let args = ["merge-base", sha1, sha2];
                let output = self.run_command_output(&args)?;

                let result = if output.status.success() {
                    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
                } else if output.status.code() == Some(1) {
                    None
                } else {
                    return Err(crate::git::CommandError::from_failed_output(
                        "git", &args, &output,
                    )
                    .into());
                };

                super::sha_cache::put_merge_base(self, sha1, sha2, &result);
                Ok(e.insert(result).clone())
            }
        }
    }

    /// Warm the same SHA cache used by individual comparisons. Each request
    /// gives the base SHA, a full head ref and the SHA that row captured.
    /// The ref only scopes Git's walk. A concurrent update can change the
    /// object Git counts, so store the answer under the SHA Git reports.
    pub fn prime_ahead_behind<'a>(
        &self,
        pairs: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
    ) {
        use rayon::prelude::*;
        let mut cold = HashMap::<&str, HashMap<&str, &str>>::new();
        for (base, name, head) in pairs {
            let key = (base.to_string(), head.to_string());
            if self.cache.ahead_behind.contains_key(&key) {
                continue;
            }
            if let Some(cached) = super::sha_cache::ahead_behind(self, base, head) {
                self.cache.ahead_behind.insert(key, cached);
            } else {
                cold.entry(base).or_default().insert(head, name);
            }
        }

        // Distinct bases can walk in parallel. Leave small groups to the
        // per-row tasks, which also cover misses and failed batches.
        cold.into_par_iter()
            .filter(|(_, heads)| heads.len() >= 8)
            .filter_map(|(base, heads)| {
                let format = format!("--format=%(objectname) %(ahead-behind:{base})");
                let output = self
                    .with_object_store_env(
                        Cmd::new("git")
                            .args(["for-each-ref", "--stdin", &format])
                            .current_dir(&self.discovery_path)
                            .context(self.logging_context())
                            .stdin_bytes(heads.into_values().collect::<Vec<_>>().join("\n")),
                    )
                    .run()
                    .ok()?;
                output.status.success().then_some(())?;
                // Git counts all base commits as behind on an unrelated history.
                let total: usize = self
                    .run_command(&["rev-list", "--count", base])
                    .ok()?
                    .trim()
                    .parse()
                    .ok()?;
                Some((base, String::from_utf8(output.stdout).ok()?, total))
            })
            .for_each(|(base, rows, total)| {
                for (head, ahead, behind) in rows.lines().filter_map(|line| {
                    let mut fields = line.split_ascii_whitespace();
                    Some((
                        fields.next()?,
                        fields.next()?.parse().ok()?,
                        fields.next()?.parse().ok()?,
                    ))
                }) {
                    let counts = if behind == total {
                        (0, 0)
                    } else {
                        (ahead, behind)
                    };
                    self.cache
                        .ahead_behind
                        .insert((base.into(), head.into()), counts);
                    super::sha_cache::put_ahead_behind(self, base, head, counts);
                }
            });
    }

    /// Warm the merge-base cache for groups of uncached commit pairs via
    /// batched `git rev-parse <a1>...<b1> ...`.
    ///
    /// Each `A...B` argument expands to `B`, `A`, and `^<base>` for each merge
    /// base (0 for unrelated histories, 1+ in Git's `get_merge_bases` order).
    /// Existing disk hits are loaded into memory so row tasks never re-read
    /// them; failing chunks stay unprimed so [`Self::merge_base_by_sha`]
    /// resolves them individually.
    pub fn prime_merge_base<'a>(&self, pairs: impl IntoIterator<Item = (&'a str, &'a str)>) {
        use rayon::prelude::*;

        let mut cold = Vec::<(&str, &str)>::new();
        let mut seen = std::collections::HashSet::<(&str, &str)>::new();
        for (sha1, sha2) in pairs {
            if sha1 == sha2 || crate::git::is_null_oid(sha1) || crate::git::is_null_oid(sha2) {
                continue;
            }
            let pair = if sha1 <= sha2 {
                (sha1, sha2)
            } else {
                (sha2, sha1)
            };
            if !seen.insert(pair) {
                continue;
            }
            let key = (pair.0.to_string(), pair.1.to_string());
            if self.cache.merge_base.contains_key(&key) {
                continue;
            }
            if let Some(cached) = super::sha_cache::merge_base(self, pair.0, pair.1) {
                self.cache.merge_base.insert(key, cached);
                continue;
            }
            cold.push(pair);
        }

        // Leave tiny batches to per-row tasks, which also cover fallbacks.
        if cold.len() < 4 {
            return;
        }

        // Chunk safely under Windows's 32 KiB CreateProcess command-line limit
        // (128 × 129 B worst-case SHA-256 ≈ 16.5 KiB) and run chunks in parallel.
        const CHUNK_SIZE: usize = 128;
        cold.par_chunks(CHUNK_SIZE).for_each(|chunk| {
            let mut args = Vec::with_capacity(chunk.len() + 1);
            args.push("rev-parse".to_string());
            args.extend(chunk.iter().map(|(a, b)| format!("{a}...{b}")));
            let Ok(stdout) = self.run_command(&args) else {
                return;
            };
            let Some(entries) = parse_rev_parse_merge_bases(chunk, &stdout) else {
                return;
            };
            for (a, b, base) in entries {
                super::sha_cache::put_merge_base(self, a, b, &base);
                self.cache
                    .merge_base
                    .insert((a.to_string(), b.to_string()), base);
            }
        });
    }

    /// SHA-keyed ahead/behind counts.
    ///
    /// Concurrent requests for the same commit pair share one result. Later
    /// runs read it from disk. [`Self::prime_ahead_behind`] fills the same
    /// cache for groups of uncached heads that share a base.
    ///
    /// Returns the number of commits unique to the head and to the base,
    /// respectively. Unrelated histories return `(0, 0)`. To distinguish
    /// them from identical tips, use [`Self::merge_base_by_sha`].
    pub fn ahead_behind_by_sha(
        &self,
        base_sha: &str,
        head_sha: &str,
    ) -> anyhow::Result<(usize, usize)> {
        let key = (base_sha.to_string(), head_sha.to_string());
        match self.cache.ahead_behind.entry(key) {
            Entry::Occupied(e) => Ok(*e.get()),
            Entry::Vacant(e) => {
                if let Some(cached) = super::sha_cache::ahead_behind(self, base_sha, head_sha) {
                    return Ok(*e.insert(cached));
                }
                let result = self.compute_ahead_behind(base_sha, head_sha)?;
                super::sha_cache::put_ahead_behind(self, base_sha, head_sha, result);
                Ok(*e.insert(result))
            }
        }
    }

    fn compute_ahead_behind(&self, base: &str, head: &str) -> anyhow::Result<(usize, usize)> {
        if base == head || self.merge_base_by_sha(base, head)?.is_none() {
            return Ok((0, 0));
        }
        // Count both sides of the symmetric difference. This excludes every
        // common ancestor, including when there are multiple merge bases.
        let result = self.run_command(&[
            "rev-list",
            "--count",
            "--left-right",
            &format!("{head}...{base}"),
        ])?;
        let (ahead, behind) = result
            .trim()
            .split_once('\t')
            .context("Missing rev-list counts")?;
        Ok((ahead.parse()?, behind.parse()?))
    }

    /// Get line diff statistics between two refs.
    ///
    /// Uses merge-base (cached) to find common ancestor, then two-dot diff
    /// to get the stats. This allows the merge-base result to be reused
    /// across multiple operations.
    ///
    /// For orphan branches with no common ancestor, returns zeros.
    pub fn branch_diff_stats(&self, base: &str, head: &str) -> anyhow::Result<LineDiff> {
        let base_sha = self.rev_parse_commit(base)?;
        let head_sha = self.rev_parse_commit(head)?;
        self.branch_diff_stats_by_sha(&base_sha, &head_sha)
    }

    /// SHA-keyed variant of [`Self::branch_diff_stats`].
    ///
    /// Inputs are commit SHAs, so no ref names are resolved.
    pub fn branch_diff_stats_by_sha(
        &self,
        base_sha: &str,
        head_sha: &str,
    ) -> anyhow::Result<LineDiff> {
        use dashmap::mapref::entry::Entry;

        // Resolve merge-base first (already primed in memory by `wt list`'s
        // merge-base pass) so orphans and ancestors short-circuit without
        // touching `HEAVY_OPS_SEMAPHORE` or the diff-stats cache, and so the
        // cache key `(merge_base, head_sha)` survives `base_sha` advancing.
        let Some(merge_base) = self.merge_base_by_sha(base_sha, head_sha)? else {
            return Ok(LineDiff::default());
        };
        if merge_base == head_sha {
            return Ok(LineDiff::default());
        }

        // Sparse checkout filters the diff by path, making the result
        // environment-dependent rather than purely SHA-determined. Skip
        // caches when sparse checkout is active.
        let sparse_paths = self.sparse_checkout_paths();
        let use_cache = sparse_paths.is_empty();

        if use_cache {
            // In-memory entry lock prevents parallel tasks from racing through
            // the file-based cache for the same SHA pair.
            match self
                .cache
                .diff_stats
                .entry((merge_base.clone(), head_sha.to_string()))
            {
                Entry::Occupied(e) => return Ok(*e.get()),
                Entry::Vacant(e) => {
                    let result =
                        self.compute_branch_diff_stats(&merge_base, head_sha, sparse_paths)?;
                    return Ok(*e.insert(result));
                }
            }
        }

        self.compute_branch_diff_stats(&merge_base, head_sha, sparse_paths)
    }

    fn compute_branch_diff_stats(
        &self,
        merge_base: &str,
        head_sha: &str,
        sparse_paths: &[String],
    ) -> anyhow::Result<LineDiff> {
        let use_cache = sparse_paths.is_empty();

        if use_cache && let Some(cached) = super::sha_cache::diff_stats(self, merge_base, head_sha)
        {
            return Ok(cached);
        }

        // Limit concurrent diff operations to reduce mmap thrash on pack files.
        // Acquired after cache check to avoid holding the semaphore on cache hits.
        let _guard = super::super::HEAVY_OPS_SEMAPHORE.acquire();

        let result = self.tree_shortstat(merge_base, head_sha, sparse_paths)?;
        if use_cache {
            super::sha_cache::put_diff_stats(self, merge_base, head_sha, result);
        }
        Ok(result)
    }

    /// Line diff statistics for what merging `branch_sha` into `target_sha`
    /// would add: `target`'s tree against the tree
    /// `git merge-tree --write-tree <target> <branch>` produces.
    ///
    /// This is the quantity the integration probe reduces to a boolean
    /// (`would_merge_add`): a branch whose changes already reached the target
    /// by squash merge, and still merge cleanly, reports nothing, where the
    /// three-dot diff from the merge-base reports everything the branch wrote.
    /// `wt list`'s `^…±` column and `⊂` symbol agree only on that clean-merge
    /// case against the primary target: `⊂` can also come from a patch-id
    /// match or the secondary target, and a conflicting merge falls back to the
    /// three-dot diff below. The merge resolves the
    /// branch against the target's current content, so counts can also differ
    /// from the three-dot diff on a branch the target has since overlapped.
    ///
    /// Reads the line counts the merge-tree probe measured, which it shares
    /// with the integration and conflict probes (see
    /// `Repository::merge_tree_outcome`), so a warm run spawns nothing. Falls
    /// back to the three-dot [`Self::branch_diff_stats_by_sha`] when a merge
    /// conflicts; orphan branches return empty directly.
    pub fn merge_add_diff_stats_by_sha(
        &self,
        target_sha: &str,
        branch_sha: &str,
    ) -> anyhow::Result<LineDiff> {
        // Unrelated histories can't be merge-tree simulated (git refuses with
        // exit 128) and have no shared baseline to diff against.
        let Some(merge_base) = self.merge_base_by_sha(target_sha, branch_sha)? else {
            return Ok(LineDiff::default());
        };
        // Already an ancestor of target (including same commit): merging adds
        // nothing, even under sparse checkout — skip `merge-tree`.
        if merge_base == branch_sha {
            return Ok(LineDiff::default());
        }
        // Pure fast-forward (target is an ancestor of branch): the merged tree
        // is `branch_sha`'s tree, so its diff against `target_sha` equals the
        // three-dot diff without running `merge-tree`.
        if merge_base == target_sha {
            return self.branch_diff_stats_by_sha(target_sha, branch_sha);
        }

        let sparse_paths = self.sparse_checkout_paths();
        let outcome = match self.merge_tree_outcome(target_sha, branch_sha)? {
            // The counts cover every path, so only a full checkout reads them.
            MergeTreeOutcome::Clean {
                diff: Some(diff), ..
            } if sparse_paths.is_empty() => return Ok(diff),
            // Same sparse-checkout rule as the three-dot diff: the pathspec
            // makes the count depend on the checkout, not only the two SHAs.
            // Measure a tree this process merged, since a recorded outcome's
            // tree may no longer exist.
            MergeTreeOutcome::Clean { .. } => {
                self.probed_merge_tree_outcome(target_sha, branch_sha)?
            }
            conflict => conflict,
        };
        match outcome {
            MergeTreeOutcome::Clean { tree, .. } => {
                let _guard = super::super::HEAVY_OPS_SEMAPHORE.acquire();
                self.tree_shortstat(target_sha, &tree, sparse_paths)
            }
            MergeTreeOutcome::Conflict => self.branch_diff_stats_by_sha(target_sha, branch_sha),
        }
    }

    /// `git diff-tree --shortstat` line counts from tree-ish `from` to `to`,
    /// limited to `sparse_paths` when a sparse checkout is active. Its
    /// arguments come from [`crate::git::diff::tree_shortstat_args`], as the
    /// merge-tree probe's do, so every `^…±` measure counts lines the same way.
    fn tree_shortstat(
        &self,
        from: &str,
        to: &str,
        sparse_paths: &[String],
    ) -> anyhow::Result<LineDiff> {
        // Sparse paths are root-relative, but git resolves pathspecs against
        // the cwd, which is the user's subdirectory when run from one.
        let sparse_pathspecs: Vec<String> = sparse_paths
            .iter()
            .map(|path| format!(":(top){path}"))
            .collect();
        let mut args = crate::git::diff::tree_shortstat_args(from, to);
        args.extend(sparse_pathspecs.iter().map(String::as_str));

        let stdout = self.run_command(&args)?;
        Ok(LineDiff::from_shortstat(&stdout))
    }
}

/// Parse `git rev-parse <a1>...<b1> ...` output into one merge-base per pair
/// (`None` for unrelated histories, first `^<base>` matching scalar
/// `git merge-base`). Returns `None` if endpoints misalign or extra output
/// trails, leaving the chunk to per-pair `git merge-base`.
fn parse_rev_parse_merge_bases<'a>(
    chunk: &[(&'a str, &'a str)],
    stdout: &str,
) -> Option<Vec<(&'a str, &'a str, Option<String>)>> {
    let mut lines = stdout.lines().peekable();
    let mut out = Vec::with_capacity(chunk.len());
    for &(a, b) in chunk {
        if lines.next() != Some(b) || lines.next() != Some(a) {
            return None;
        }
        let mut first_base = None;
        while let Some(base) = lines.peek().and_then(|line| line.strip_prefix('^')) {
            lines.next();
            if first_base.is_none() {
                first_base = Some(base.to_owned());
            }
        }
        out.push((a, b, first_base));
    }
    if lines.next().is_some() {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use crate::testing::TestRepo;

    #[test]
    fn recent_commit_subjects_with_zero_count_is_none() {
        let test_repo = TestRepo::with_initial_commit();
        let wt = test_repo.repo.current_worktree();

        assert_eq!(wt.recent_commit_subjects(None, 0), None);
    }

    #[test]
    fn parse_commit_message_details_output_rejects_odd_field_count() {
        let err =
            super::parse_commit_message_details_output("subject\0body\0dangling").unwrap_err();
        assert!(
            err.to_string().contains("subject/body pairs"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn parse_rev_parse_merge_bases_rejects_misaligned_and_trailing_output() {
        let chunk = [("aaaa", "bbbb")];
        assert_eq!(
            super::parse_rev_parse_merge_bases(&chunk, "wrong\naaaa\n"),
            None
        );
        assert_eq!(
            super::parse_rev_parse_merge_bases(&chunk, "bbbb\naaaa\n^cccc\nextra\n"),
            None
        );
    }
}

#[cfg(test)]
mod count_tests {
    use super::Repository;
    use crate::testing::TestRepo;

    #[test]
    fn batch_and_scalar_counts_agree_across_moves_orphans_and_multiple_merge_bases() {
        let test = TestRepo::with_initial_commit();
        let main0 = test.git_output(&["rev-parse", "main"]);
        let tree = test.git_output(&["rev-parse", "main^{tree}"]);
        let commit = |name: &str, parents: &[&str]| {
            let mut args = vec!["commit-tree", tree.as_str(), "-m", name];
            for parent in parents {
                args.extend(["-p", *parent]);
            }
            let sha = test.git_output(&args);
            test.run_git(&["update-ref", &format!("refs/heads/{name}"), &sha]);
            sha
        };
        // Two merges of the same parents have two best common ancestors.
        let left = commit("left", &["main"]);
        let right = commit("right", &["main"]);
        let base = commit("base", &[&left, &right]);
        let peer = commit("peer", &[&right, &left]);
        let orphan = commit("orphan", &[]);
        commit("topic", &[&base]);
        commit("another", &[&base]);
        let repo = Repository::at(test.root_path()).unwrap();
        let snap = repo.inventory_snapshot().unwrap();
        let first = snap.resolve("topic").unwrap();
        let second = commit("topic", &[first]);

        // Exercise batched merge-base priming before scalar lookups populate
        // caches: covers ancestor, fast-forward, diverged, orphan, criss-cross,
        // identical, and null-OID pairs.
        fn ordered<'a>(a: &'a str, b: &'a str) -> (&'a str, &'a str) {
            (a.min(b), a.max(b))
        }
        let (peer_lo, peer_hi) = ordered(&base, &peer);
        let expected_peer_base = test.git_output(&["merge-base", peer_lo, peer_hi]);
        let mb_pairs = [
            (base.as_str(), left.as_str()),
            (base.as_str(), first),
            (left.as_str(), right.as_str()),
            (base.as_str(), orphan.as_str()),
            (base.as_str(), peer.as_str()),
            (base.as_str(), base.as_str()),
            (base.as_str(), crate::git::NULL_OID),
        ];
        repo.prime_merge_base(mb_pairs);
        for (a, b, expected) in [
            (base.as_str(), left.as_str(), Some(left.clone())),
            (base.as_str(), first, Some(base.clone())),
            (left.as_str(), right.as_str(), Some(main0)),
            (base.as_str(), orphan.as_str(), None),
            (base.as_str(), peer.as_str(), Some(expected_peer_base)),
        ] {
            assert_eq!(
                super::super::sha_cache::merge_base(&repo, a, b),
                Some(expected.clone())
            );
            assert_eq!(repo.merge_base_by_sha(a, b).unwrap(), expected);
        }
        // Orphan and ancestor short-circuits in `branch_diff_stats_by_sha`
        // return empty without writing to `diff-stats/`.
        assert_eq!(
            repo.branch_diff_stats_by_sha(&base, &orphan).unwrap(),
            crate::git::LineDiff::default()
        );
        assert_eq!(
            repo.branch_diff_stats_by_sha(&base, &left).unwrap(),
            crate::git::LineDiff::default()
        );
        assert_eq!(
            super::super::sha_cache::diff_stats(&repo, &base, &left),
            None
        );
        // A failing chunk (missing commit object) leaves its pairs unprimed.
        let missing = "1111111111111111111111111111111111111111";
        repo.prime_merge_base([
            (missing, left.as_str()),
            (missing, right.as_str()),
            (missing, base.as_str()),
            (missing, orphan.as_str()),
        ]);
        assert_eq!(
            super::super::sha_cache::merge_base(&repo, missing, &base),
            None
        );

        // A warm prime loads disk hits (including cached `None` orphans) into
        // memory so row tasks don't re-read disk.
        let warm_repo = Repository::at(test.root_path()).unwrap();
        warm_repo.prime_merge_base(mb_pairs);
        let (orphan_lo, orphan_hi) = ordered(&base, &orphan);
        let orphan_key = (orphan_lo.to_owned(), orphan_hi.to_owned());
        assert_eq!(
            warm_repo
                .cache
                .merge_base
                .get(&orphan_key)
                .map(|e| e.clone()),
            Some(None)
        );

        let names: Vec<_> = snap
            .local_branches()
            .iter()
            .map(|b| format!("refs/heads/{}", b.name))
            .collect();
        repo.prime_ahead_behind(
            names
                .iter()
                .map(|name| (base.as_str(), name.as_str(), snap.resolve(name).unwrap())),
        );
        for (head, expected) in [(&second, (2, 0)), (&peer, (1, 1)), (&orphan, (0, 0))] {
            assert_eq!(
                super::super::sha_cache::ahead_behind(&repo, &base, head),
                Some(expected)
            );
            assert_eq!(repo.compute_ahead_behind(&base, head).unwrap(), expected);
        }
        assert_eq!(repo.ahead_behind_by_sha(&base, first).unwrap(), (1, 0));
        assert_eq!(repo.ahead_behind_by_sha(&base, &second).unwrap(), (2, 0));
    }
}
