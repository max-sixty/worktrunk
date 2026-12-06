//! Worktree data collection with parallelized git operations.
//!
//! This module provides an efficient approach to collecting worktree data:
//! - All tasks flattened into a single Rayon work queue
//! - Network tasks (CI, URL) sorted to run last
//! - Progressive updates via channels (update UI as each task completes)
//!
//! ## Skeleton Performance
//!
//! The skeleton (placeholder table with loading indicators) must render as fast as possible
//! to give users immediate feedback. Every git command before skeleton adds latency.
//!
//! ### Forks on the Critical Path
//!
//! A steady-state run reaches the skeleton through five `git` subprocess
//! forks (six in repos with `extensions.worktreeConfig=true` — see #3
//! below, where the sixth runs inside prewarm). Fork *count* is O(1) —
//! independent of worktree or branch count — because each batches as much
//! as it can. Fork *work* scales with N (refs read, SHAs resolved); on a
//! fast Linux system N=40 lands ~30–80 ms.
//!
//! | # | Command | Source | Role |
//! |---|---------|--------|------|
//! | 1 | `git rev-parse --git-common-dir --is-inside-work-tree --show-toplevel --git-dir --symbolic-full-name HEAD` | [`Repository::prewarm`] (`prewarm_rev_parse`) | Five facts in one fork: shared `.git`, in-worktree gate, worktree root, per-worktree `.git/worktrees/<name>`, current branch. Populates process-global caches. Parallel with #2 at process startup. |
//! | 2 | `git config --list -z` (cwd = discovery path) | [`Repository::prewarm`] (`prewarm_git_config`) | Whole merged config (system + global + local) in one shot, NUL-delimited so values containing `\n` or `=` parse unambiguously. Stashed in `GIT_CONFIG_PRELOAD` keyed by discovery path; every later `config_last("…")` reads from memory. Parallel with #1. |
//! | 3 | `git config --list -z` (cwd = `git_common_dir`) | [`Repository::prewarm`] post-pass (`prewarm_git_config_from_common_dir`) | **Conditional.** [`Repository::at`] consumes #2's preload into `cache.all_config`, so `all_config()` is a memory hit on a normal repo. In `extensions.worktreeConfig=true` repos, #2's read is declined — `--list` from a linked worktree misses the main-worktree `config.worktree` overrides (most importantly `core.bare = true` for the `myproject/.git + sibling worktrees` layout) — and prewarm re-forks from the common dir after its threads join, preloading the full merged set. [`Repository::all_config`] forks the same command on demand only when prewarm never ran for the path (a non-base `Repository::at`, tests). See `prewarm_git_config` for the full reasoning. |
//! | 4 | `git worktree list --porcelain` | [`Repository::list_worktrees`] | Path, HEAD SHA, branch, and flags per worktree — the row source for the skeleton. The picker prelude triggers this once for `num_items_estimate`; collect's rayon scope then hits the cache. **Plus one `git rev-parse --git-dir` per live detached worktree**, run inside the same cache initializer (`finalize_worktrees`): git lists a mid-rebase worktree only as detached, so each detached worktree's git dir is resolved (a stale one's is its registration, read without a fork) and its `rebase-{merge,apply}/head-name` read to recover the branch. These are the one O(N) fork group before the skeleton — O(detached worktrees), forked together through `Cmd::run_concurrently`. |
//! | 5 | `git for-each-ref --format=… refs/heads/` | [`Repository::local_branches`] inside collect's `rayon::scope` | Local branch tips (name, SHA, committer date, upstream) for branch-only rows (`branches=true`), the stale-default-branch check, and the post-skeleton ref snapshot. `remotes=true` adds a sibling `refs/remotes/` fork; otherwise the snapshot runs that scan after the skeleton. Runs beside #4, which is the longer of the two on a repo with many worktrees. |
//! | 6 | `git log --no-walk --no-show-signature --format=… SHA₁ … SHA_N` | collect, after the scope | Batched commit metadata for every worktree HEAD + branch tip. See breakdown below. |
//!
//! Things that *look* like forks but aren't, on the steady-state path:
//! `git config worktrunk.default-branch`, `git config --bool core.bare`,
//! `git config remote.*.url`, [`Repository::is_bare`] — each is a
//! `config_last("…")` lookup served from #2's in-memory map (or from #3
//! when the conditional fork above did fire). They appear in the rayon
//! scope as logical fetches but no subprocess fires for them warm. The
//! same is true for [`Repository::default_branch`] once
//! `worktrunk.default-branch` is cached (the steady-state case).
//!
//! Things that fire **once per repo, ever**:
//!
//! - [`Repository::default_branch`] falling through to
//!   `git ls-remote --symref <remote> HEAD` when neither
//!   `worktrunk.default-branch` nor `refs/remotes/<remote>/HEAD` is set.
//!   100 ms – 2 s on the wire. The result persists to
//!   `worktrunk.default-branch` so subsequent runs are a cache hit. This is
//!   worktrunk's one accepted wire-path exception — see AGENTS.md →
//!   "Network Access".
//!
//! **Stale default branch warning:** before the skeleton, `warn_stale_default`
//! compares the persisted `default_branch()` against #5's local branch
//! inventory. #5 always runs, in `wt list` and the picker alike, so the check
//! never adds a fork.
//!
//! ### #6 — the batched commit-details fork
//!
//! ```text
//! git log --no-walk --no-show-signature \
//!   --format=%H%x00%h%x00%ct%x00%T%x00%s \
//!   SHA₁ SHA₂ … SHA_N
//! ```
//!
//! - `--no-walk` — don't traverse history. Without it, `git log SHA₁ SHA₂`
//!   walks the ancestry of each starting point and prints thousands of
//!   commits. With it, one record per named SHA. Turns this from
//!   O(history) into O(N refs).
//! - `--no-show-signature` — skip GPG verification. If `gpg.program` is set
//!   and any of these commits are signed, the default forks `gpg` per
//!   commit; disabled here.
//! - `--format=%H%x00%h%x00%ct%x00%T%x00%s` — five fields per commit,
//!   NUL-separated because subjects can contain anything except NUL:
//!   - `%H` full SHA, `%h` abbreviated SHA, `%ct` committer date (Unix
//!     epoch), `%T` tree SHA, `%s` subject (first line of message).
//!
//! SHAs come from #4 (worktree HEADs) ∪ #5 (branch tips) ∪ remote-branch
//! tips (with `--remotes`). Repeats stay in argv; git collapses them in its
//! output. Argv length scales with N — Linux `ARG_MAX` (~128 KB) bounds the
//! unchunked form at roughly 3,000 SHAs.
//!
//! What each field feeds:
//! - `%ct` — sort order on the skeleton. This is why #6 is pre-skeleton; the
//!   skeleton can't pick row order without it.
//! - `%ct` again, post-skeleton — Age column ("3 hours ago").
//! - `%s` post-skeleton — Message column.
//! - `%h` pre-skeleton — the abbreviated SHA every surface renders: the Commit
//!   cell, a detached row's Branch cell, `--format=json`. Folded onto the rows
//!   right after they're built, because both cells are identity columns (no
//!   placeholder to fill in later) and the two columns size to the widths git
//!   chose. It rides a fork `%ct` already paid for, so this costs nothing.
//! - `%T` post-skeleton — primes the `commit_tree` cache so the per-row
//!   `CommittedTreesMatch` / `WouldMergeAdd` tree lookups never fork
//!   `git rev-parse <sha>^{tree}` (see [`Repository::commit_details_many`]).
//!
//! Tree SHAs, subjects, and abbreviated SHAs ride along for free: git resolves
//! each commit object to read its timestamp anyway, so the extra bytes add no
//! measurable latency to the round trip. Without this batch you'd be forking
//! `git log -1` (and `rev-parse ^{tree}`) per SHA later — same data, N forks
//! instead of one. The full `(short_sha, timestamp, subject)` map feeds the
//! pre-skeleton `%h` fold and the post-skeleton loop that populates
//! `ListItem.commit`.
//!
//! When the batch fails (e.g., a listed SHA was deleted mid-run), the
//! failure is surfaced once and Age/Message cells render placeholders for
//! that run.
//!
//! ### Non-git work on the path
//!
//! Negligible latency, but worth naming:
//! - Path canonicalization — detect current worktree.
//! - Project config file read (`.config/wt.toml`) via
//!   `ProjectConfig::load`. [`Repository::url_template`] reads `list.url`
//!   from this file — TOML I/O, not git config, and no subprocess.
//! - Config resolution — merge project-specific settings (uses cached
//!   project identifier).
//! - CI column width hint — one read of `.git/wt/cache/pr-number/max.json`
//!   (skipped when the CI task is skipped); the skeleton can't size the CI
//!   column without it.
//!
//! ### First-run behavior
//!
//! On a fresh clone with `worktrunk.default-branch` unset,
//! [`Repository::default_branch`] adds one extra step on the path: try
//! `refs/remotes/<remote>/HEAD` locally, fall through to
//! `git ls-remote --symref` (the wire-path exception above), fall further
//! back to local inference (`init.defaultBranch`, common branch names).
//! The result is cached to `worktrunk.default-branch` so every subsequent
//! run is a memory hit served from #2.
//!
//! ## Pipeline
//!
//! Every step from `collect()`'s entry to the first task result, with the
//! thread each runs on and every point where one thread blocks on another.
//! `wt list` runs `collect()` on the main thread; the picker runs it on its
//! `picker-collect` thread after a prelude on the main thread (below). Both
//! phase scopes are `rayon::scope` calls made from outside any pool, so they
//! run on the **global** rayon pool — the pool skim's matcher uses — while
//! the task pool and the picker's previews run on [`COLLECT_POOL`].
//!
//! ```text
//! collect() thread                         rayon workers
//! ────────────────                         ─────────────
//! redirect_objects_for_observation
//! J1 rayon::scope ───────────────────────┬─ list_worktrees        [cell]  worktree list --porcelain
//!    (global pool; body = spawns only)   │     └─ finalize_worktrees:     rev-parse --git-dir × detached
//!                                        │        (run_concurrently: children only, no pool wait)
//!                                        │        + read rebase-{merge,apply}/head-name
//!                                        ├─ local_branches        [cell]  for-each-ref refs/heads/
//!                                        ├─ remote_branches       [cell]  for-each-ref refs/remotes/ (--remotes)
//!                                        ├─ default_branch, is_bare, url_template, config()
//!                                        │                        [cells] config map / .config/wt.toml
//!    join ◄──────────────────────────────┘ (waits for the slowest: worktree list + backfill)
//! stale-default check, branch-only rows    CPU
//! commit_details_many                      git log --no-walk (1 fork, serial)
//! sort; build rows                         CPU + is_worktree_at_expected_path × worktrees
//! custom columns, task plan                CPU
//! [picker] ci_status::populate_from_cache  one ci-status/<branch>.json read per row (serial)
//! layout; render skeleton ─────────────────── FIRST PAINT (wt list)
//! [picker] on_skeleton: rows → skim ───────── FIRST PAINT (picker)
//!          then spawn preview precompute onto COLLECT_POOL (first row: every mode;
//!          branch-only rows: default mode), then maybe_spawn_comments (its job
//!          resolves the forge, which may fork `git remote get-url`)
//! J2 rayon::scope ───────────────────────┬─ switch_previous
//!    (global pool)                       ├─ inventory_snapshot    J1's branch inventories
//!                                        │     for-each-ref refs/remotes/ unless J1 ran it
//!                                        │     + ahead-behind/ cache reads; cold: %(ahead-behind) walk
//!                                        ├─ prime_upstream_ahead_behind_cache
//!                                        │     cold: one %(ahead-behind) walk per upstream
//!                                        └─ prime_worktree_path_caches
//!                                              canonicalize + read .git × worktrees
//!                                              └─ spawn start_fsmonitor_daemon_at × worktrees
//!                                                    socket connect; fork `start` on a miss
//!    join ◄──────────────────────────────┘ (waits for the slowest)
//! integration_targets, prime_comparison_base, is_previous, commit fields    CPU
//! generate + sort work items               CPU
//! std::thread ─► J3 COLLECT_POOL.install(par_bridge) ── work items in queue order,
//!                                                      each: git subprocess(es) → tx.send
//! paint Age/Message
//! W4 drain_results: rx.recv_timeout until every sender drops or the deadline passes
//! ```
//!
//! Nothing between J1's join and the skeleton overlaps with anything else:
//! the commit-details fork, row building, and (picker) the CI-cache reads run
//! one after another on the collect thread. Nothing between the skeleton and
//! J3 overlaps with the task pool either: the pool opens only after J2 joins.
//! The snapshot reuses J1's inventories, so on a warm ahead-behind cache it
//! forks at most the `refs/remotes/` scan J1 skipped (none in the picker,
//! whose prelude already ran it); cold, it adds an `%(ahead-behind)` walk.
//!
//! ### Picker prelude
//!
//! Before `collect()` starts, the picker's main thread runs, in order:
//! `prewarm_info` (one `rev-parse`), `head_sha` (one `rev-parse HEAD`), a
//! speculative `UnifiedDiff` preview for the current worktree on
//! [`COLLECT_POOL`] (not joined), and the `num_items_estimate` — which calls
//! `list_worktrees` (worktree list + rebase backfill) and, with branches or
//! remotes shown, `local_branches` / `remote_branches`. The estimate only
//! counts rows, so it does not need the backfill, but it pays for it on the
//! main thread before skim starts. The speculative preview resolves its
//! comparison base through `inventory_snapshot`, which reads the same
//! `local_branches` / `remote_branches` cells, so the estimate may block on a
//! cell that preview job is initializing. `collect()`'s J1 then finds every
//! inventory cached.
//!
//! ### Blocking waits
//!
//! | Wait | Site | Blocked thread | Released when |
//! |------|------|----------------|---------------|
//! | J1, J2 `rayon::scope` join | `collect()` | collect thread (outside the pool: parked, doesn't steal); scope bodies and spawns run on global-pool workers, which steal while waiting | every spawn returns |
//! | J3 `install` + `par_bridge` | work-item thread | the spawned `std::thread`; pool workers steal | every item returns |
//! | W4 channel receive | `drain_results` | collect thread | all senders drop, or the drain deadline |
//! | `RepoCache` `OnceCell` (`worktrees`, `local_branches`, `remote_branches`, `default_branch`, `project_config`, `resolved_config`, `comparison_base`, `sparse_checkout_paths`, …) | any accessor | any thread that reads a cell while another thread is initializing it (a caller that finds it empty runs the initializer itself) | the running initializer returns |
//! | `DashMap` entry (`GIT_DIRS`, `WORKTREE_ROOTS`, `commit_tree`, `effective_remote_urls`, …) | per-key accessors | a thread touching the same shard while `or_insert_with` forks under the shard lock | that fork returns |
//! | `CMD_SEMAPHORE` (32) | `Cmd::run`, `run_concurrently`, `pipe_into` on background threads | the caller | a running command exits (a permit spans one child, or one `run_concurrently` batch) |
//! | `HEAVY_OPS_SEMAPHORE` (4), `LLM_SEMAPHORE` (8) | heavy diff/rev-list tasks; summaries | the task | a heavy op / LLM call finishes; each is taken before `CMD_SEMAPHORE`, never after |
//! | Child processes | every fork | the forking thread | the child exits |
//!
//! ### Deadlock freedom
//!
//! The waits above cannot form a cycle as long as one rule holds: **a cell
//! initializer waits only on its own child processes, on semaphore permits,
//! and on other cells — never on a rayon join, scope, or parallel iterator,
//! and never on a channel.** Rayon joins happen only at the phase boundaries
//! drawn above (J1–J3) and in command-level orchestration, never inside a
//! repository accessor.
//!
//! Why the rule suffices: a thread that waits on a cell is waiting on a
//! thread that is *running* that cell's initializer (a caller that finds the
//! cell empty runs the initializer itself, so no one waits on an initializer
//! that is merely queued). That initializer waits only on children, which
//! wait on nothing in this process; on permits, which are held only across a
//! child's lifetime (or taken in a fixed order: heavy/LLM before command);
//! and on other cells, whose initializers obey the same rule. So every chain
//! of waits ends at a child process. What the rule excludes is a rayon wait
//! inside an initializer: a waiting rayon thread runs other queued jobs, and
//! if one of those reads the cell being initialized, it waits on its own
//! thread's stack frame and never returns. `wt step prune` reads
//! `list_worktrees` from inside its own `par_iter`, which is how a
//! `par_iter` inside the worktree-list initializer deadlocked. The rebase
//! backfill therefore forks through `Cmd::run_concurrently`, which waits on
//! children only.
//!
//! ### Direct reads of git's files
//!
//! Four steps read state from the git directory instead of asking git:
//! the rebase backfill's `head-name` read (inside `list_worktrees`), the `.git` reads in
//! `prime_worktree_path_caches` (in J2), the fsmonitor socket connect
//! (in J2), and the `GitOperation` task's `operation_in_progress_at` (in J3).
//!
//! ### Why the Age/Message paint
//!
//! Those two columns carry no task — their data is the `ListItem.commit`
//! populated after J2 — so without an explicit repaint they'd sit on the
//! skeleton placeholder until the row's first *task* result happened to
//! redraw it, lagging behind the slower task-driven columns (and a cache-warm
//! Summary preview). The paint runs *after* the worker pool is spawned — so
//! the slow git subprocesses (the long pole) aren't delayed by it — but
//! *before* the drain renders any result, so Age/Message still reach the
//! screen ahead of every task-driven column. Reading `all_items` here is
//! race-free: the worker thread only sends results through the channel, and
//! the drain (the sole `all_items` mutator) hasn't started.
//! `render_skeleton_row` fills Age/Message from `item.commit` while every task
//! column keeps its placeholder.
//!
//! ### Why fsmonitor daemons are started before the task pool
//!
//! When git's builtin fsmonitor is enabled and no daemon runs for a worktree,
//! the first git command there spawns one itself, and a command that does so
//! under parallel load can hang (the workaround scalar adopted in
//! <https://gitlab.com/gitlab-org/git/-/merge_requests/148>; jj hit the same
//! hang in <https://github.com/jj-vcs/jj/issues/6440>). The requirement is per
//! worktree — a daemon started before that worktree's first command — but J2
//! meets it with a barrier: every start returns before any task runs. In the
//! steady state every daemon is already up, and `start_fsmonitor_daemon_at`
//! detects that by connecting to `<git-dir>/fsmonitor--daemon.ipc` without
//! forking. The connect fails when that path exceeds the platform's socket
//! path limit (104 bytes on macOS, which git itself works around), so
//! worktrees with long git-dir paths still fork `git fsmonitor--daemon start`
//! on every run, which reports the daemon already running.
//!
//! When adding new features, ask: "Can this be computed after skeleton?" If yes, defer it.
//! The skeleton shows `·` placeholder for gutter symbols, filled in when data loads.
//!
//! ### Measured phase timings
//!
//! One traced run each on a 143-worktree repo (16 detached, ~90 local
//! branches, 5 worktrees whose socket path exceeds the limit), warm caches,
//! release build, `-vv` tracing. Milliseconds from process start.
//!
//! | Milestone | `wt list --progressive` | picker (`WORKTRUNK_PICKER_DRY_RUN`) |
//! |-----------|------:|------:|
//! | `List collect started` | 41 | 161 (after an ~85ms prelude) |
//! | worktree list returns (runs beside `refs/heads/` scan) | 82 | 127 (prelude) |
//! | rebase backfill returns | 95 | 156 (prelude) |
//! | commit-details `git log` returns | 123 | 222 |
//! | skeleton / rows sent to skim | ~130 | ~294 |
//! | `Spawning worker thread` (J2 joined) | 171 | 494 |
//! | `All results drained` | 984 | — |
//!
//! In the picker, the preview precompute spawned at the skeleton (one
//! `diff-tree` per branch-only row) competes with J2 and the work that
//! precedes it for CPU, which is why its skeleton-to-pool gap is 200ms
//! against `wt list`'s 46ms.
//!
//! Reproduce end-to-end via
//! `cargo bench --bench time_to_first_output -- list`; for a per-phase
//! breakdown, see `benches/AGENTS.md` under "Analyzing a trace":
//!
//! ```bash
//! cargo run -p wt-perf --release -- timeline -- -C <repo> list --progressive
//! ```
//!
//! ## Unified Collection Architecture
//!
//! Progressive and buffered modes use the same collection and rendering code.
//! The only difference is whether intermediate updates are shown during collection:
//! - Progressive: renders a skeleton table and updates rows/footer as data arrives (TTY),
//!   or renders once at the end (non-TTY)
//! - Buffered: collects silently, then renders the final table
//!
//! Both modes render the final table in `collect()`, ensuring a single canonical rendering path.
//!
//! **Flat parallelism**: All tasks (for all worktrees and branches) are collected into a single
//! work queue and processed via Rayon's thread pool. This avoids nested parallelism and keeps
//! utilization high regardless of worktree count (pool size is set at startup; default is 2x CPU
//! cores unless `RAYON_NUM_THREADS` is set).
//!
//! **Task ordering**: Work items are sorted so local git operations run first, network tasks
//! (CI status, URL health checks) run last, and within each class rows run in display order.
//! Workers pull items through `par_bridge`, which hands them out in that order. A splitting
//! `into_par_iter` would not: it gives each worker a contiguous slice, so the slices holding
//! the last rows and the network tasks start at once, and the top rows a user is looking at
//! could settle last. This ensures the table fills in quickly with local data, from the top,
//! while slower network requests complete in the background.
//!
//! ## Caching
//!
//! Sibling caches live under `.git/wt/cache/`. Each uses a different key scheme because
//! the underlying operations differ in what their output depends on. All three share
//! [`worktrunk::cache`] for the filesystem mechanics (read, write, clear, count) so
//! there's one implementation of the torn-write semantics and error policy across
//! every kind.
//!
//! | Directory | Module | Key | Staleness |
//! |-----------|--------|-----|-----------|
//! | `merge-tree-conflicts/` | `git::repository::sha_cache` | `{sha1}-{sha2}.json` (sorted) | Never — content-addressed |
//! | `merge-add-probe/` | `git::repository::sha_cache` | `{branch_sha}-{target_sha}.json` | Never — content-addressed |
//! | `is-ancestor/` | `git::repository::sha_cache` | `{base_sha}-{head_sha}.json` | Never — content-addressed |
//! | `has-added-changes/` | `git::repository::sha_cache` | `{branch_sha}-{target_sha}.json` | Never — content-addressed |
//! | `diff-stats/` | `git::repository::sha_cache` | `{base_sha}-{head_sha}.json` | Never — content-addressed |
//! | `merge-add-stats/` | `git::repository::sha_cache` | `{target_sha}-{branch_sha}.json` | Never — content-addressed |
//! | `ahead-behind/` | `git::repository::sha_cache` | `{base_sha}-{head_sha}.json` | Never — content-addressed |
//! | `merge-base/` | `git::repository::sha_cache` | `{sha1}-{sha2}.json` (sorted) | Never — content-addressed |
//! | `ci-status/` | `commands::list::ci_status::cache` | `{branch}.json` | TTL 30–60s + HEAD SHA check |
//! | `summary/{branch}/` | `summary` | `{diff_hash}.json` | Miss if no file exists for the current hash; siblings pruned on write |
//!
//! ### Key schemes
//!
//! - **SHA-pair**: pure function of two commit SHAs. Never stale, no TTL, no invalidation.
//!   Used by all `sha_cache` kinds (merge-tree conflicts, merge-add probes, ancestry
//!   checks, file-change probes, diff stats, ahead/behind counts, merge-base).
//! - **Branch + TTL + HEAD**: external mutable state (CI API, remote refs). TTL bounds
//!   staleness; the HEAD check invalidates early when the branch moves.
//! - **Branch + content-addressed hash in filename**: content hash (SHA-256
//!   prefix of the combined diff) lives in the filename, so a cache hit is
//!   "file exists for this hash". Prune-on-write removes stale sibling hashes
//!   for the branch, keeping the cache bounded at ~1 entry per branch without
//!   needing an LRU sweep.
//!
//! ### Which tasks hit which cache
//!
//! | Task | Cache |
//! |------|-------|
//! | `MergeTreeConflicts` | `sha_cache` (merge-tree-conflicts) |
//! | `WorkingTreeConflicts` | `sha_cache` (merge-tree-conflicts, tree-SHA keyed) |
//! | `WouldMergeAdd` | `sha_cache` (merge-add-probe) |
//! | `IsAncestor` | `sha_cache` (is-ancestor) |
//! | `HasFileChanges` | `sha_cache` (has-added-changes) |
//! | `BranchDiff` | `sha_cache` (merge-add-stats; diff-stats for the three-dot fallback on a conflicting merge; both skipped when sparse checkout is active) |
//! | `AheadBehind`, `Upstream` | `sha_cache` (ahead-behind for counts, merge-base for the orphan check); on a cold cache both columns are pre-filled from `for-each-ref %(ahead-behind:SHA)` walks — one against the default branch (`^↕`, in `RefSnapshot::capture_ahead_behind`) and one per unique upstream SHA (`Remote⇅`, in `Repository::prime_upstream_ahead_behind_cache`) |
//! | `CiStatus` | `ci_status::cache` |
//! | `SummaryGenerate` | `summary` |
//!
//! Every other task re-runs on each invocation.
//!
//! ### Already optimized (not cache candidates)
//!
//! - `CommittedTreesMatch` — resolves both commit→tree SHAs through the
//!   in-memory `commit_tree` cache, which the pre-skeleton commit-details
//!   `git log` batch primes via `%T` (see [`Repository::commit_details_many`]).
//!   So on the `wt list` path it forks nothing per row — the tree SHAs are
//!   already in memory.
//!
//! ### Cached via tree SHA
//!
//! `WorkingTreeConflicts` snapshots tracked changes as a tree SHA, then checks
//! for merge conflicts via `has_merge_conflicts_by_tree_with_base_sha`. The tree
//! SHA is content-addressed and stable — identical tracked state produces the
//! same SHA.
//!
//! When tracked changes exist, the task copies the index to a temp file, runs
//! `git add -u`, then `write-tree`. Untracked files remain part of the worktree
//! status but do not participate in this advisory conflict estimate.
//!
//! The cache key is `(base_commit_sha, branch_head_sha+tree_sha)`. The branch HEAD
//! SHA captures the merge-base dependency. On cache miss, `has_merge_conflicts_by_tree_with_base_sha`
//! creates an ephemeral commit via `git commit-tree` for merge-tree; on cache
//! hit, no commit is created.
//!
//! ### Fundamentally uncacheable
//!
//! Some task outputs depend on state outside the commit graph:
//!
//! - `WorkingTreeDiff` — uncommitted changes and index state
//! - `GitOperation` — presence of `.git/rebase-merge`, `.git/rebase-apply`, or `MERGE_HEAD`
//! - `UserMarker` — local git config value
//! - `UrlStatus` — TCP connect to a local dev server port; real-time by nature
//!
//! All but `UrlStatus` are cheap enough that caching would not pay back. `UrlStatus` is
//! bounded at 50ms per item; a stale "active" result when the server just died is worse
//! than the probe cost.

mod execution;
mod results;
mod tasks;
mod types;

use anyhow::Context;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::LazyLock;

use anstyle::Style;
use color_print::cformat;
use crossbeam_channel as chan;
use once_cell::sync::OnceCell;
use rayon::prelude::*;
use worktrunk::git::{
    ErrorExt, LocalBranch, RemoteBranch, Repository, WorktreeId, WorktreeInfo, WorktreeRef,
};
use worktrunk::styling::{
    INFO_SYMBOL, eprintln, format_with_gutter, hint_message, info_message, terminal_width,
    truncate_visible, warning_message,
};

use crate::commands::is_worktree_at_expected_path;
use worktrunk::styling::println;

use super::model::{CommitDetails, ListItem, WorktreeData};
use super::progressive::RenderTarget;
use super::progressive_table::ProgressiveTable;

// Re-exports for sibling modules (columns.rs, render.rs, layout.rs)
pub(crate) use tasks::parse_port_from_url;
pub(crate) use types::TaskKind;

// Internal imports
pub(crate) use execution::ExpectedResults;
use execution::{work_items_for_branch, work_items_for_worktree};
use results::drain_results;
use types::DrainOutcome;
use types::{MissingResult, TaskError, TaskResult};

/// Dedicated rayon pool for git-heavy worktree collection and preview
/// pre-compute, kept off the global pool.
///
/// The picker (skim) runs its per-keystroke fuzzy matcher and result sort on
/// the **global** rayon pool. Worktrunk's collection floods that same pool with
/// blocking git subprocess tasks (status, diff, rev-list, merge-base…), one
/// batch per worktree, plus the preview orchestrator's per-mode `git diff` /
/// `git log` tasks. With only `2× CPU` global workers, all blocked on
/// subprocesses, skim's matcher queues behind the flood and the picker freezes
/// for seconds on the first keystroke, scaling with worktree count.
///
/// Routing collection and preview work through this pool leaves the global pool
/// free for skim. Same isolation pattern as `copy::COPY_POOL` and
/// `remove_dir::REMOVE_POOL`, but sized like the global pool
/// ([`collect_pool_num_threads`], i.e. `2× CPU`, honoring `RAYON_NUM_THREADS`)
/// so collection throughput is unchanged. The goal is separation, not a
/// smaller pool.
pub(crate) static COLLECT_POOL: LazyLock<rayon::ThreadPool> = LazyLock::new(|| {
    let num_threads = collect_pool_num_threads(std::env::var_os("RAYON_NUM_THREADS").is_some());
    rayon::ThreadPoolBuilder::new()
        .num_threads(num_threads)
        .build()
        .expect("failed to build collect thread pool")
});

/// The `num_threads` argument for [`COLLECT_POOL`]. When `RAYON_NUM_THREADS`
/// is set, return 0 so Rayon reads and validates the env var itself.
/// Otherwise return [`crate::rayon_thread_count`] (`2× CPU`), since Rayon's
/// own default is `1× CPU`. Takes the env presence as a parameter so both
/// branches are unit-testable without mutating process-global environment.
fn collect_pool_num_threads(rayon_num_threads_set: bool) -> usize {
    if rayon_num_threads_set {
        0
    } else {
        crate::rayon_thread_count()
    }
}

struct TableRenderPlan {
    progressive_table: Option<ProgressiveTable>,
    header: String,
    rows: Vec<String>,
    summary: String,
    shown_explanations: Option<(std::path::PathBuf, super::ShownExplanations)>,
}

impl TableRenderPlan {
    fn render(mut self) -> anyhow::Result<bool> {
        if std::env::var_os("WORKTRUNK_FIRST_OUTPUT").is_some() {
            // `progressive_table` is always `None` here: `collect()` early-exits
            // for `WORKTRUNK_FIRST_OUTPUT` whenever progressive rendering is on
            // (`show_progress || progressive_handler.is_some()`), so this render
            // path runs only in buffered mode.
            println!("{}", self.header);
            return Ok(true);
        }

        if let Some(mut table) = self.progressive_table.take() {
            table.finalize(self.rows, self.summary)?;
        } else {
            print_buffered_table(&self.header, &self.rows, &self.summary);
        }
        if let Some((path, shown)) = self.shown_explanations {
            worktrunk::cache::write_json(&path, &shown);
        }
        Ok(false)
    }
}

fn print_buffered_table(header: &str, rows: &[String], summary: &str) {
    println!("{header}");
    for row in rows {
        println!("{row}");
    }
    // The summary narrates the table rather than being part of the answer
    // (`--format=json` omits it), so it goes to stderr and piped stdout ends
    // cleanly after the last row. The progressive path keeps it on stdout:
    // there it's a repainted row of the table region.
    eprintln!();
    eprintln!("{summary}");
}

/// Options for controlling what data to collect.
///
/// This is operation parameters for a single `wt list` invocation, not a cache.
/// For cached repo data, see Repository's global cache.
#[derive(Clone)]
pub struct CollectOptions {
    /// The background tasks to run, derived from the columns that will render
    /// (`columns::required_tasks_for_render`). `collect` plans this once from the
    /// `[list] columns` selection and the gates; nothing hand-writes a task set.
    ///
    /// This drives both work-item generation (the spawn loops in
    /// `work_items_for_worktree` / `work_items_for_branch`) and column visibility
    /// (the layout filter calls `ColumnKind::renders_given_run`). A task runs iff
    /// some rendered column needs it, so an unrendered column's tasks never run.
    ///
    /// There is no blanket default: `collect` plans this from the `[list] columns`
    /// selection, and single-item callers (statusline) declare their columns via
    /// [`CollectOptions::for_columns`]. A caller states which columns it renders;
    /// the tasks follow.
    pub tasks: std::collections::HashSet<TaskKind>,

    /// URL template from project config (e.g., "http://localhost:{{ branch | hash_port }}").
    /// Expanded per-item in task spawning (post-skeleton) to minimize time-to-skeleton.
    pub url_template: Option<String>,

    /// LLM command for summary generation (from commit.generation config).
    /// None if not configured — SummaryGenerate task will be skipped.
    pub llm_command: Option<String>,

    /// Default branch resolved for this list invocation. `None` when unset
    /// or when the persisted value was stale (branch deleted externally).
    /// Tasks read this through `TaskContext::default_branch` so a stale
    /// persisted value degrades silently (empty cells) here rather than
    /// emitting a cascade of "ambiguous argument" errors from every task.
    pub default_branch: Option<String>,
    /// Integration targets resolved for this list invocation. The diverged
    /// case carries both local and upstream so per-branch tasks can OR
    /// over them, matching `Repository::integration_reason`. `None` when
    /// the default branch is unset or stale.
    pub integration_targets: Option<worktrunk::git::IntegrationTargets>,

    /// Captured ref state for this list invocation.
    ///
    /// Built once during the pre-skeleton phase (or during single-item
    /// population) and shared (cheaply, behind `Arc`) into every task.
    /// Tasks resolve target ref names to commit SHAs through this snapshot,
    /// then call the `_by_sha` variants of cached methods, so every task
    /// reads the same point-in-time ref state. The full list path may include
    /// batched ahead/behind data; single-item callers intentionally use a
    /// plain ref snapshot and let per-row tasks fall back to per-pair
    /// queries. `None` when capture failed (degraded mode).
    pub snapshot: Option<std::sync::Arc<worktrunk::git::RefSnapshot>>,

    /// Whether this invocation needs per-file mtimes (schema 2 JSON's
    /// `worktree.modified_at`). Only JSON output reads it — the list path
    /// and the statusline's schema 2 JSON; table, text statusline and
    /// picker renders leave it off, so they never pay the
    /// `--untracked-files=all` query or the mtime stat loop in
    /// `compute_working_tree_diff`. `false` unless the caller sets it (see
    /// `collect()`).
    pub needs_mtime: bool,
}

impl CollectOptions {
    /// Build options whose task plan is derived from the columns that will
    /// render under `gates` — the canonical "declare the columns, get the tasks"
    /// entry, so nothing hand-writes a task set. The context fields (url
    /// template, llm command, snapshot, …) start empty; callers set what they
    /// need (e.g. `CollectOptions { url_template, ..for_columns(cols, &gates) }`).
    ///
    /// `collect` builds its options directly — it has the context fields already
    /// resolved — so this is for the single-item callers (statusline). They
    /// render the default column set, not a `[list] columns` selection, so the
    /// plan uses [`ColumnSource::Default`](super::columns::ColumnSource).
    pub fn for_columns(
        rendered: impl IntoIterator<Item = super::columns::ColumnKind>,
        gates: &super::columns::ColumnGates,
    ) -> Self {
        Self {
            tasks: super::columns::required_tasks_for_render(
                rendered,
                super::columns::ColumnSource::Default,
                gates,
            ),
            url_template: None,
            llm_command: None,
            default_branch: None,
            integration_targets: None,
            snapshot: None,
            needs_mtime: false,
        }
    }
}

fn worktree_branch_set(worktrees: &[WorktreeInfo]) -> HashSet<&str> {
    worktrees
        .iter()
        .filter_map(|wt| wt.branch.as_deref())
        .collect()
}

/// Progressive callback used by the picker to mirror `wt list`'s skeleton-first
/// rendering into the skim TUI.
///
/// `collect()` owns the layout and re-renders each row as task results land.
/// The handler receives pre-rendered strings so it doesn't need to share the
/// layout across threads (`LayoutConfig` is `!Sync` via an interior
/// `Cell<&'static str>`).
pub trait PickerProgressHandler: Send + Sync {
    /// Fired once after items are initialized and layout is computed, but
    /// before any task results arrive. `rendered` is one entry per item,
    /// with fast fields (branch, path, head) populated and blank
    /// placeholders for slow cells. `header` is the column-header line;
    /// the handler calls `render()` / `plain_text()` as needed. `grid` is
    /// the layout's column geometry, for rows rendered outside collect
    /// (the picker's `--prs` rows align their cells to it).
    fn on_skeleton(
        &self,
        items: Vec<super::model::ListItem>,
        rendered: Vec<String>,
        header: worktrunk::styling::StyledLine,
        grid: super::layout::ColumnGrid,
    );

    /// Fired after a single task result updates row `idx`. `rendered` is the
    /// new line — write it through the item's shared state and wake the picker
    /// to repaint (skim 4.x renders on demand, not on a timer). `item` is the
    /// row's current model carrying the just-updated fields; the picker reads
    /// `pr_status` from it to feed the live `pr` preview tab, which cannot see
    /// the frozen skeleton snapshot.
    fn on_update(&self, idx: usize, rendered: String, item: &super::model::ListItem);

    /// Rewrite every row's rendered line from `rendered` and repaint. The
    /// handler writes one slot per row — slot writes are idempotent — then
    /// pokes skim. Two callers, both handing over a full set of freshly
    /// rendered rows:
    /// - the post-skeleton commit paint (Age/Message filled from the
    ///   pre-skeleton batch, every task column still on its placeholder),
    /// - the 200ms reveal (placeholder promoted from blank to `·`: rows that
    ///   have data use `format_list_item_line`, rows still at skeleton state
    ///   use the skeleton renderer).
    fn repaint_rows(&self, rendered: Vec<String>);

    /// Stash a pre-formatted warning line. Skim owns the terminal while
    /// collect runs on the picker's bg thread, so eprintln from collect
    /// would corrupt the rendered frame. The picker drains stashed lines
    /// after `Skim::run_with` returns, when stderr is safe again.
    fn stash_warning(&self, line: String);

    /// Fired once before `collect` returns `Ok(Some(_))`. Lets the picker
    /// kick off the deferred tier of background work — secondary preview
    /// modes for items 1..N, and LLM summaries for items 1..N.
    /// `COLLECT_POOL` serves both pipelines. Deferring this tier
    /// until drain-end keeps low-priority preview submissions out of
    /// the injector while row tasks dominate worker deques.
    ///
    /// Not fired on the `WORKTRUNK_SKELETON_ONLY` / `WORKTRUNK_FIRST_OUTPUT`
    /// benchmark early-exit, nor on the empty-listing return, which carries an
    /// empty `ListData` but exits before `on_skeleton`. Default: no-op.
    fn on_collect_complete(&self) {}

    /// Hand the picker a clone of the collect layout, right after `on_skeleton`.
    /// `LayoutConfig` is `!Sync`, so the handler stows it behind a lock for the
    /// collector to read at `alt-x` time, where it renders a `/ branch` row on
    /// the same grid as the worktree rows (the in-place morph). Default: no-op —
    /// only the picker needs it. Column geometry is stable after skeleton (the
    /// `--prs` rows already rely on that via `grid`), so one clone here suffices.
    fn provide_layout(&self, _layout: &super::layout::LayoutConfig) {}
}

/// Controls how show flags (branches/remotes/full) are determined in [`collect`].
pub enum ShowConfig {
    /// Flags already resolved by the caller (used by the picker).
    ///
    /// The picker is always `wt list --full` (`show_full` is implicit): it
    /// fetches every field for its preview tabs, so it has no skip set to pass —
    /// `collect` derives the task set from the columns like every other caller.
    Resolved {
        show_branches: bool,
        show_remotes: bool,
        /// Wall-clock deadline for the collect phase. `None` uses the default
        /// [`DRAIN_TIMEOUT`](results::DRAIN_TIMEOUT) and shows a warning on timeout.
        collect_deadline: Option<std::time::Instant>,
        /// Width used when computing the layout. `None` falls back to the
        /// terminal width; the picker passes an explicit width because the
        /// list only gets part of the terminal (the rest is preview).
        list_width: Option<usize>,
        /// Progressive callback for the picker. When set, `collect` emits
        /// skeleton + per-update events through it. Results still flow into
        /// the returned `ListData` as usual.
        progressive_handler: Option<std::sync::Arc<dyn PickerProgressHandler>>,
    },
    /// Raw CLI flags; config resolution deferred to collect's parallel phase
    /// so project_identifier runs concurrently with other git operations.
    /// The collect deadline is resolved from config internally.
    DeferredToParallel {
        cli_branches: bool,
        cli_remotes: bool,
        cli_full: bool,
        cli_minimal: bool,
    },
}

/// On the reveal tick, every row is re-rendered. Rows that have already
/// received at least one task result use `format_list_item_line` so still-
/// pending cells pick up the promoted `·`; rows with no data yet stay on
/// the skeleton renderer to avoid flashing seeded defaults like "55y". The
/// `has_data` bitmap is the only state needed to make that choice. Callers
/// pass the post-reveal placeholder (always [`super::render::PLACEHOLDER`]
/// in production — the reveal tick is what promotes blank to dot).
fn render_reveal(
    has_data: &[bool],
    items: &[super::model::ListItem],
    layout: &super::layout::LayoutConfig,
    placeholder: &str,
) -> Vec<String> {
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            if has_data[idx] {
                layout.format_list_item_line(item, placeholder)
            } else {
                layout.render_skeleton_row(item, placeholder).render()
            }
        })
        .collect()
}

fn format_loading_footer(footer_base: &str, progress: Option<(usize, usize)>) -> String {
    let dim = Style::new().dimmed();
    let message = match progress {
        Some((completed, total)) => format!("{completed}/{total} tasks complete — {footer_base}"),
        None => format!("{footer_base} — loading details…"),
    };
    format!("{INFO_SYMBOL} {dim}{message}{dim:#}")
}

/// Build the progressive-table footer shown while the drain is stalled.
///
/// Pure so it can be snapshot-tested without spinning up the live table.
/// `first_name` is a branch / display name from the pending set;
/// `pending_count` is the total outstanding-result count (≥ 1).
fn format_stall_footer(
    footer_base: &str,
    completed: usize,
    total: usize,
    pending_count: usize,
    first_kind: TaskKind,
    first_name: &str,
) -> String {
    let kind_name = first_kind.display_name();
    let waiting_clause = if pending_count == 1 {
        cformat!("waiting on <underline>{kind_name}</> for <underline>{first_name}</>")
    } else {
        cformat!(
            "waiting on {pending_count} tasks, including <underline>{kind_name}</> for <underline>{first_name}</>"
        )
    };
    format_loading_footer(
        &format!("no recent progress; {waiting_clause} — {footer_base}"),
        Some((completed, total)),
    )
}

/// Caps on the message shown per failed task: at most `MAX_LINES` lines,
/// each at most `MAX_COLS` columns. Real git errors fit well under both
/// (the index.lock guidance is ~7 short lines); the caps exist so a
/// crashing task command (an LLM summary tool dumping a stack trace, or
/// one enormous line of output) can't flood the warning block. The `-vv`
/// diagnostic hint that follows the warning is the route to full output.
const TASK_FAILURE_MESSAGE_MAX_LINES: usize = 12;
const TASK_FAILURE_MESSAGE_MAX_COLS: usize = 500;

/// Render one entry of the task-failure warning: `branch: task-name`,
/// with a single-line message inline in parens and a multi-line message
/// indented underneath — git's recovery guidance (e.g. the index.lock
/// "remove the file manually" paragraph) must survive display. The
/// caller joins entries and wraps them in one gutter block.
fn format_task_failure(name: &str, kind: TaskKind, message: &str) -> String {
    let mut rendered = cformat!("<bold>{}</>: {}", name, kind.display_name());
    let message = message.trim();
    let line_count = message.lines().count();
    if line_count > 1 {
        for line in message.lines().take(TASK_FAILURE_MESSAGE_MAX_LINES) {
            let line = truncate_visible(line.trim_end(), TASK_FAILURE_MESSAGE_MAX_COLS);
            rendered.push('\n');
            if !line.is_empty() {
                rendered.push_str("  ");
                rendered.push_str(&line);
            }
        }
        if line_count > TASK_FAILURE_MESSAGE_MAX_LINES {
            let extra = line_count - TASK_FAILURE_MESSAGE_MAX_LINES;
            let plural = if extra == 1 { "" } else { "s" };
            rendered.push('\n');
            rendered.push_str(&format!("  … ({extra} more line{plural})"));
        }
    } else if !message.is_empty() {
        let message = truncate_visible(message, TASK_FAILURE_MESSAGE_MAX_COLS);
        rendered.push_str(&format!(" ({message})"));
    }
    rendered
}

/// Emit the drain-timeout warning + hint when the default 120s
/// `DRAIN_TIMEOUT` was hit. No-op for `Complete` outcomes or when an
/// explicit `collect_deadline` was supplied — those are intentional
/// truncations the caller controls.
///
/// Split out so tests can drive it with a synthetic `DrainOutcome::TimedOut`
/// without spinning up a real 120s drain.
fn handle_drain_timeout(
    drain_outcome: DrainOutcome,
    collect_deadline: Option<std::time::Instant>,
    emit: &dyn Fn(String),
) {
    if collect_deadline.is_none()
        && let DrainOutcome::TimedOut {
            received_count,
            items_with_missing,
        } = drain_outcome
    {
        let diag = format_drain_timeout_diag(received_count, &items_with_missing);
        emit(warning_message(&diag).to_string());
        emit(
            hint_message(cformat!(
                "A git command likely hung; for details, re-run with <underline>-v</>; for a diagnostic file, re-run with <underline>-vv</>"
            ))
            .to_string(),
        );
    }
}

/// Build the drain-timeout diagnostic shown when the default 120s
/// `DRAIN_TIMEOUT` is hit. Returns the pre-formatted warning text — the
/// caller wraps it in `warning_message` and routes through the picker stash
/// or stderr. Pure so tests can exercise it without spinning up a 120s drain.
fn format_drain_timeout_diag(
    received_count: usize,
    items_with_missing: &[MissingResult],
) -> String {
    let mut diag = format!(
        "Listing worktrees timed out after {}s ({received_count} results received)",
        results::DRAIN_TIMEOUT.as_secs()
    );

    if !items_with_missing.is_empty() {
        const MAX_SHOWN: usize = 5;
        diag.push_str("; blocked tasks:");
        let mut missing_lines: Vec<String> = items_with_missing
            .iter()
            .take(MAX_SHOWN)
            .map(|result| {
                let missing_names: Vec<&str> = result
                    .missing_kinds
                    .iter()
                    .map(|k| k.display_name())
                    .collect();
                cformat!("<bold>{}</>: {}", result.name, missing_names.join(", "))
            })
            .collect();
        if let Some(extra) = items_with_missing
            .len()
            .checked_sub(MAX_SHOWN)
            .filter(|n| *n > 0)
        {
            missing_lines.push(format!("… and {extra} more"));
        }
        diag.push_str(&format!(
            "\n{}",
            format_with_gutter(&missing_lines.join("\n"), None)
        ));
    }
    diag
}

/// Collect worktree data with rendering driven by `render_target`.
///
/// - [`RenderTarget::Table { progressive: true }`]: renders a skeleton
///   immediately and updates rows in place as data arrives, then morphs the
///   skeleton into the final table.
/// - [`RenderTarget::Table { progressive: false }`]: collects silently, then
///   prints the final table once.
/// - [`RenderTarget::Json`]: collects silently and returns data without
///   writing to stdout. Used by `--format=json` and the picker (which has its
///   own progressive UI driven via `ShowConfig::Resolved::progressive_handler`).
///
/// `needs_mtime` is true only when the caller reads per-file mtimes (schema 2
/// JSON's `worktree.modified_at`). When false, the working-tree diff task
/// skips the mtime stat loop and every porcelain query in the invocation uses
/// `--untracked-files=normal` instead of `all`.
pub fn collect(
    repo: &Repository,
    show_config: ShowConfig,
    render_target: RenderTarget,
    needs_mtime: bool,
) -> anyhow::Result<Option<super::model::ListData>> {
    // `wt list`'s merge and conflict probes write ephemeral Git objects
    // (`write-tree`, `commit-tree`, `merge-tree --write-tree`) that nothing
    // references. Redirect them into a temporary object database so they leave
    // no unreachable objects behind and still work in a read-only checkout.
    let redirected = repo.redirect_objects_for_observation()?;
    let repo = &redirected;
    let show_progress = matches!(render_target, RenderTarget::Table { progressive: true });
    let render_table = matches!(render_target, RenderTarget::Table { .. });
    worktrunk::trace::instant("List collect started");

    // Remote rows requested up front; config can still add them after phase 1.
    let fetch_remotes = match &show_config {
        ShowConfig::Resolved { show_remotes, .. } => *show_remotes,
        ShowConfig::DeferredToParallel { cli_remotes, .. } => *cli_remotes,
    };

    // Phase 1: Parallel fetch of ALL independent git data
    //
    // Key insight: most operations don't depend on each other. By running them all
    // in parallel via rayon::scope, we minimize wall-clock time. Dependencies:
    //
    // - worktree list: independent (needed for filtering and SHAs)
    // - default_branch: independent (git config + verify)
    // - is_bare: independent (git config, cached for later use)
    // - url_template: independent (loads project config via show-toplevel)
    // - project_identifier: independent (git config for remote URL; warms cache
    //   for is_worktree_at_expected_path and config resolution)
    // - local_branches: independent (one `for-each-ref refs/heads/`, cached on
    //   `RepoCache`). Fetched whatever the row flags say: config may turn on
    //   branch rows, and the post-skeleton ref snapshot is built from it.
    // - remote_branches: independent (one `for-each-ref refs/remotes/`, cached
    //   on `RepoCache`). Fetched here only when remote rows are requested, so
    //   the skeleton never waits on a scan it doesn't render: a repo with many
    //   remote branches and few worktrees would otherwise paint later. The
    //   snapshot scans it after the skeleton when this didn't.
    //
    // After this scope completes, we have all raw data and can do CPU-only work.
    let default_branch_cell: OnceCell<Option<String>> = OnceCell::new();
    let url_template_cell: OnceCell<Option<String>> = OnceCell::new();

    rayon::scope(|s| {
        s.spawn(|_| {
            // Prime the worktree list on `RepoCache`; consumers below read it
            // through `repo.list_worktrees()`.
            let _ = repo.list_worktrees();
        });
        s.spawn(|_| {
            let _ = default_branch_cell.set(repo.default_branch());
        });
        s.spawn(|_| {
            // Populate is_bare cache (value used later via repo_path)
            let _ = repo.is_bare();
        });
        s.spawn(|_| {
            let _ = url_template_cell.set(repo.url_template());
        });
        s.spawn(|_| {
            // Warm project_identifier + user config caches — used by
            // is_worktree_at_expected_path and config resolution. Running this here
            // avoids sequential git commands later on the critical path.
            let _ = repo.config();
        });
        s.spawn(|_| {
            // Prime the branch inventories on `RepoCache`; consumers below
            // read them through `repo.local_branches()` / `remote_branches()`.
            let _ = repo.local_branches();
        });
        s.spawn(|_| {
            if fetch_remotes {
                let _ = repo.remote_branches();
            }
        });
    });

    // Extract results.
    //
    // The worktree list is empty for a bare repo with no linked worktrees. That
    // is not a reason to stop: `--branches` still has rows to list there, and a
    // listing with no rows at all owes the user a message rather than a silent
    // exit (see the `all_items.is_empty()` gate below).
    let worktrees: &[WorktreeInfo] = repo.list_worktrees().context("Failed to list worktrees")?;
    // Both cells are unconditionally `set()` inside the rayon scope above, so
    // `into_inner()` is always `Some`. Use `.flatten()` rather than `.unwrap()`
    // to honor the no-unwrap rule and match the sibling cells below.
    let default_branch = default_branch_cell.into_inner().flatten();
    let url_template = url_template_cell.into_inner().flatten();

    // Resolve show flags: merge CLI overrides with config (warmed in parallel phase)
    let (
        show_branches,
        show_remotes,
        show_full,
        minimal,
        collect_deadline,
        list_width,
        progressive_handler,
    ) = match show_config {
        ShowConfig::Resolved {
            show_branches,
            show_remotes,
            collect_deadline,
            list_width,
            progressive_handler,
        } => (
            show_branches,
            show_remotes,
            // Picker is the only `Resolved` caller and fetches every field for
            // its preview tabs regardless of which columns render.
            true,
            false,
            collect_deadline,
            list_width,
            progressive_handler,
        ),
        ShowConfig::DeferredToParallel {
            cli_branches,
            cli_remotes,
            cli_full,
            cli_minimal,
        } => {
            let config = repo.config();
            let show_branches = cli_branches || config.list.branches();
            let show_remotes = cli_remotes || config.list.remotes();
            // `--minimal` outranks an inherited `[list] full`; clap rejects it
            // beside `--full`.
            let show_full = !cli_minimal && (cli_full || config.list.full());
            // Resolve the collect budget from merged config (--full disables it)
            let collect_deadline = if show_full {
                None
            } else {
                config.list.timeout().map(|d| std::time::Instant::now() + d)
            };
            (
                show_branches,
                show_remotes,
                show_full,
                cli_minimal,
                collect_deadline,
                None,
                None,
            )
        }
    };

    // The picker (`wt switch`) drives a skim TUI that owns the terminal while
    // collect runs on a background thread. Any stderr write from collect
    // would overlay the picker's rendered frame and corrupt skim's clear
    // math, so warnings go through the handler's stash instead — picker
    // drains and emits them after `Skim::run_with` returns.
    let emit_warning = |line: String| {
        if let Some(h) = progressive_handler.as_ref() {
            h.stash_warning(line);
        } else {
            eprintln!("{line}");
        }
    };

    // Opportunistic stale-default-branch check: `default_branch` above is
    // the persisted value, now trusted without validation on the hot path.
    // Cross-check against the enumerated branch set and surface a warning
    // if it's been deleted externally. When `show_branches` is off but a
    // persisted default is set and isn't a worktree branch, check the local
    // branch inventory anyway (scanned above) so the warning fires on plain
    // `wt list` too — otherwise downstream tasks resolve against the stale
    // ref and emit a cascade of "ambiguous argument" noise instead of one
    // clean warning.
    let worktree_branches = worktree_branch_set(worktrees);
    let needs_stale_check = default_branch
        .as_deref()
        .is_some_and(|b| !worktree_branches.contains(b));
    let fetched_local: Option<&[LocalBranch]> = if show_branches || needs_stale_check {
        Some(repo.local_branches()?)
    } else {
        None
    };
    // Two questions, deliberately separate. Whether the persisted default
    // resolves decides what downstream tasks may resolve against; whether to
    // say so decides only what the user reads.
    let default_branch_missing = needs_stale_check
        && fetched_local.is_some_and(|all| {
            !all.iter()
                .any(|b| Some(b.name.as_str()) == default_branch.as_deref())
        });
    // An empty inventory is a repo with no commits yet, not a branch someone
    // deleted. `infer_default_branch_locally` resolves `symbolic-ref HEAD`,
    // which names `main` in a fresh `git init --bare -b main` before
    // `refs/heads/main` exists, so warning here would report a branch that was
    // never created as externally deleted — and the hint's remedy loops,
    // because clearing the persisted value only lets the next run re-infer it.
    // Only the message is suppressed: the value is still dropped below.
    let warn_stale_default =
        default_branch_missing && fetched_local.is_some_and(|all| !all.is_empty());

    // Filter local branches to those without worktrees (CPU-only, no git
    // commands). With `show_branches` off there are no branch-only rows.
    let branches_without_worktrees: Vec<(String, String)> = fetched_local
        .unwrap_or(&[])
        .iter()
        .filter(|_| show_branches)
        .filter(|b| !worktree_branches.contains(b.name.as_str()))
        .map(|b| (b.name.clone(), b.commit_sha.clone()))
        .collect();

    if warn_stale_default && let Some(branch) = default_branch.as_deref() {
        emit_warning(
            warning_message(cformat!(
                "Configured default branch <bold>{branch}</> does not exist locally"
            ))
            .to_string(),
        );
        emit_warning(
            hint_message(cformat!(
                "To reset, run <underline>wt config state default-branch clear</>"
            ))
            .to_string(),
        );
    }

    // When the persisted default doesn't resolve, drop it for downstream
    // tasks. Tasks that resolve against it (ahead-behind,
    // merge-tree-conflicts, etc.) would otherwise emit a cascade of "ambiguous
    // argument" errors; passing `None` here preserves the old None-returns
    // silent-skip behavior that callers already handle for repos with no
    // default branch. This follows the missing value, not the warning: a repo
    // with no branches at all raises no message and still must not resolve
    // against a branch that isn't there.
    let default_branch = if default_branch_missing {
        None
    } else {
        default_branch
    };
    // Remote branches that aren't tracked by any local branch. Filtering
    // happens over the cached inventories — no extra subprocess.
    let remote_branches: Vec<RemoteBranch> = if show_remotes {
        let tracked: HashSet<&str> = repo
            .local_branches()?
            .iter()
            .filter_map(|b| b.upstream_short.as_deref())
            .collect();
        repo.remote_branches()?
            .iter()
            .filter(|r| !tracked.contains(r.short_name.as_str()))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    // Build each Git subject once and keep it paired with the inventory entry
    // it describes. The registered path remains available for display and
    // commands; the subject's ID owns canonical path equality.
    let worktree_subjects: Vec<(&WorktreeInfo, WorktreeRef)> =
        worktrees.iter().map(|wt| (wt, wt.worktree_ref())).collect();

    // Detect current worktree using git rev-parse --show-toplevel (via WorkingTree::root).
    // This correctly handles worktrees placed inside other worktrees (e.g., .worktrees/ layout)
    // by letting git resolve the actual worktree root rather than using prefix matching.
    let current_worktree_id = repo.current_worktree().root().ok().map(WorktreeId::new);
    // Main worktree is the primary worktree (for sorting and is_main display).
    // - Normal repos: the main worktree (repo root)
    // - Bare repos: the default branch's worktree
    //
    // `None` when a bare repo has no worktree on the default branch — none at
    // all, or every one detached or on another branch. That is a normal answer
    // rather than an error: no row is flagged main, and paths are shortened
    // relative to the repo root, where `home_path()` also lands.
    let primary_id = repo.primary_worktree()?.as_ref().map(WorktreeId::new);
    let (main_worktree_path, main_worktree_id) = {
        let main = primary_id.as_ref().and_then(|id| {
            worktree_subjects
                .iter()
                .find(|(_, worktree_ref)| worktree_ref.id() == id)
        });
        match main {
            Some((wt, worktree_ref)) => (wt.path.clone(), Some(worktree_ref.id().clone())),
            None => (repo.repo_path()?.to_path_buf(), None),
        }
    };

    // Defer previous_branch lookup until after skeleton - set is_previous later
    // (skeleton shows placeholder gutter, actual symbols appear when data loads)

    // Phase 3: Batch fetch commit details (timestamp + subject) for all SHAs
    // from worktrees + branches. The returned map is the single canonical
    // source of commit details — sorting below and post-skeleton item
    // population both read from it. A SHA git couldn't read (a HEAD naming
    // an absent object) is omitted from the map and gets its own warning, so
    // only its rows go without details; a whole-batch failure is surfaced as
    // a warning and degrades every row to empty-cell placeholders (no hidden
    // per-SHA recovery forks).
    //
    // Null OIDs from unborn branches have no commit to read and are expected,
    // so they stay out of the batch and out of the missing-object warning.
    let all_shas: Vec<&str> = worktrees
        .iter()
        .map(|wt| wt.head.as_str())
        .chain(
            branches_without_worktrees
                .iter()
                .map(|(_, sha)| sha.as_str()),
        )
        .chain(
            remote_branches
                .iter()
                .map(|branch| branch.commit_sha.as_str()),
        )
        .filter(|sha| *sha != worktrunk::git::NULL_OID)
        .collect();
    let commit_details_map = match repo.commit_details_many(&all_shas) {
        Ok(map) => {
            let mut missing: Vec<&str> = all_shas
                .iter()
                .copied()
                .filter(|sha| !map.contains_key(*sha))
                .collect();
            missing.sort_unstable();
            missing.dedup();
            for sha in missing {
                emit_warning(
                    warning_message(cformat!(
                        "Commit <bold>{sha}</> not found in repository; its rows show no commit details"
                    ))
                    .to_string(),
                );
            }
            map
        }
        Err(err) => {
            // Surface git's actual stderr (when available via the typed leaf)
            // rather than our `CommandError` summary.
            let detail = err.display_message();
            emit_warning(
                warning_message(cformat!("Failed to batch-fetch commit details: {detail}"))
                    .to_string(),
            );
            std::collections::HashMap::new()
        }
    };

    // Sort worktrees: current first, main second, then by timestamp descending
    let sorted_worktrees = sort_worktrees_with_cache(
        worktree_subjects,
        main_worktree_id.as_ref(),
        current_worktree_id.as_ref(),
        &commit_details_map,
    );

    // Sort branches by timestamp (most recent first)
    let branches_without_worktrees = sort_by_timestamp_desc_with_cache(
        branches_without_worktrees,
        &commit_details_map,
        |(_, sha)| sha.as_str(),
    );
    let remote_branches =
        sort_by_timestamp_desc_with_cache(remote_branches, &commit_details_map, |branch| {
            branch.commit_sha.as_str()
        });

    // Branches living in more than one worktree. Every row on such a branch
    // is flagged, including the one `wt` resolves to: that choice is git's
    // listing order, so no row is the legitimate one.
    let duplicated = worktrunk::git::duplicated_branches(worktrees);

    // URL template already fetched in parallel join (layout needs to know if column is needed)
    // Initialize worktree items with identity fields and None for computed fields
    let mut all_items: Vec<ListItem> = sorted_worktrees
        .iter()
        .map(|(wt, worktree_ref)| {
            let is_main = main_worktree_id.as_ref() == Some(worktree_ref.id());
            let is_current = current_worktree_id.as_ref() == Some(worktree_ref.id());
            // is_previous set to false initially - computed after skeleton
            let is_previous = false;

            // Check if worktree is at its expected path based on config
            // template. A detached worktree has no branch to imply a path, so
            // it isn't off-template — it has its own `⊘`, and flagging it here
            // too would spend the `⚐` on a state the row already reports.
            let branch_worktree_mismatch =
                wt.branch.is_some() && !is_worktree_at_expected_path(wt, repo, repo.user_config());

            let mut worktree_data =
                WorktreeData::from_worktree(wt, is_main, is_current, is_previous);
            worktree_data.branch_worktree_mismatch = branch_worktree_mismatch;
            worktree_data.duplicate_branch = wt
                .branch
                .as_deref()
                .is_some_and(|branch| duplicated.contains(branch));

            // URL expanded post-skeleton to minimize time-to-skeleton
            ListItem::new_worktree(worktree_ref.clone(), worktree_data)
        })
        .collect();

    // Initialize branch items (local and remote) - URLs expanded post-skeleton
    let branch_start_idx = all_items.len();
    all_items.extend(
        branches_without_worktrees
            .iter()
            .map(|(name, sha)| ListItem::new_branch(sha.clone(), name.clone())),
    );

    let remote_start_idx = all_items.len();
    all_items.extend(remote_branches.iter().map(|branch| {
        ListItem::new_remote_branch(
            branch.commit_sha.clone(),
            branch.remote_name.clone(),
            branch.local_name.clone(),
        )
    }));

    // Abbreviated SHAs land here, before layout and the skeleton, rather than
    // with the rest of the commit bundle below. The Commit cell and a detached
    // row's Branch cell both render `short_sha`, and both are identity columns —
    // they carry no placeholder and must not re-text as the row settles. Sizing
    // those columns needs the width too, and layout runs a few lines down. The
    // batch this reads was already on the pre-skeleton path for `%ct`, so the
    // move costs no fork. Rows the batch didn't cover (unborn branches, a failed
    // batch) keep the empty string and render an empty cell.
    for item in &mut all_items {
        if let Some((short_sha, _, _)) = commit_details_map.get(item.head()) {
            item.short_sha = short_sha.clone();
        }
    }

    // Gate inputs for the task-planning decision below. `llm_command` also flows
    // into each `TaskContext` (the per-item SummaryGenerate guard) further down.
    let config = repo.config();
    let llm_command = config.commit_generation.command.clone();

    // Custom [list.custom-columns] values expand before layout: their inputs
    // (branch, worktree identity, vars and branch_config from the bulk config
    // snapshot) are already in memory, so cells paint with the skeleton and
    // column widths are measured from content like Branch/Path. Pure CPU — no
    // subprocess.
    //
    // A broken column definition aborts `wt list` with the error. The picker
    // shares this path but runs collect on a background thread while skim
    // owns the terminal, so it can't surface an abort — it stashes a warning
    // (drained after the picker closes) and renders without custom columns.
    let custom_columns =
        match super::custom_columns::resolve_custom_columns(&config.list.custom_columns, repo) {
            Ok(columns) => columns,
            Err(e) if progressive_handler.is_some() => {
                emit_warning(warning_message(format!("Custom columns disabled: {e}")).to_string());
                Vec::new()
            }
            Err(e) => return Err(e),
        };
    if !custom_columns.is_empty() {
        let all_vars = repo.all_vars_from_snapshot()?;
        let all_branch_config = repo.all_branch_config_from_snapshot()?;
        super::custom_columns::expand_custom_columns(
            &custom_columns,
            &mut all_items,
            &all_vars,
            &all_branch_config,
            repo,
        );
    }

    // `[list] columns` selects/reorders the columns to render. Names address
    // built-ins or custom columns (by header → resolved index), so the custom
    // names are passed in resolution order. Like custom columns, a bad name
    // aborts `wt list` but only degrades the picker (which can't surface an
    // abort mid-render), so the same `progressive_handler` fork applies. An
    // empty selection means "use the default column set".
    let custom_names: Vec<&str> = custom_columns.iter().map(|c| c.name.as_str()).collect();
    let selected_columns =
        match super::columns::parse_selected_columns(&config.list.columns, &custom_names) {
            Ok(columns) => columns,
            Err(e) if progressive_handler.is_some() => {
                emit_warning(warning_message(format!("Column selection ignored: {e}")).to_string());
                Vec::new()
            }
            Err(e) => return Err(e),
        };

    // Decide, in one place, which background tasks to run: the union of the
    // tasks every column the rendered table needs. This is the canonical "what
    // do we need" stage — the spawn loop fires exactly this set, and the layout
    // filter renders exactly the columns it feeds. Three shapes:
    //
    // - `wt list` table → the `[list] columns` selection (source `Listed`), or
    //   `all_columns` (source `Default`) when nothing narrows it. The `Listed`
    //   source lets an explicit selection override the preset gates (`--full`,
    //   `[list] summary`): listing `ci` runs its task without `--full`. The
    //   data-source gates (`[commit.generation]`, a url template) still drop a
    //   column whose data can't be produced, however it was requested.
    // - picker → `all_columns` for its preview tabs, unioned with the selection's
    //   forced-on columns so its table matches `wt list`'s. The union matters for
    //   a listed `summary` that `Default` alone wouldn't plan (LLM command set,
    //   `[list] summary` off): without it the picker would hide a column `wt list`
    //   shows. CI is already covered — the picker is always `show_full`.
    // - `--format json` → `all_columns` alone (source `Default`), so the
    //   selection reaches it in neither direction: the every-field contract
    //   (`src/cli/mod.rs`) rules out narrowing, and a display setting must not
    //   decide whether a machine-readable call reaches a forge — `--full` is
    //   the switch for that (#3787).
    //
    // So a branch/path `ls` alias over many dirty worktrees runs no `git status`
    // / diffs / ahead-behind walks (#3133), while a default column gated off by
    // `--full` stays off until the user passes `--full` or lists it.
    let gates = super::columns::ColumnGates {
        show_full,
        summary_enabled: config.list.summary(),
        has_llm_command: llm_command.is_some(),
        has_url_template: url_template.is_some(),
    };
    let listed_plan = || {
        super::columns::required_tasks_for_render(
            selected_columns.iter().copied(),
            super::columns::ColumnSource::Listed,
            &gates,
        )
    };
    let full_plan = || {
        super::columns::required_tasks_for_render(
            super::columns::all_columns(),
            super::columns::ColumnSource::Default,
            &gates,
        )
    };
    // The picker runs `collect` with a handler and no table render; JSON is the
    // remaining handler-less non-table shape.
    let tasks = if minimal {
        // `--minimal`: the inventory alone, whatever the columns or config ask.
        std::collections::HashSet::new()
    } else if progressive_handler.is_some() {
        // Picker: the full set plus the selection's forced-on columns (a no-op
        // when nothing is selected).
        let mut tasks = full_plan();
        tasks.extend(listed_plan());
        tasks
    } else if render_table && !selected_columns.is_empty() {
        listed_plan()
    } else {
        // `wt list` with no selection, and every `--format json` run.
        full_plan()
    };

    // Which gated fact families the plan requested — recorded on `ListData`
    // so JSON output can distinguish "not requested" from "undetermined".
    let collected = super::model::Collected {
        minimal,
        ci: tasks.contains(&TaskKind::CiStatus),
        summary: tasks.contains(&TaskKind::SummaryGenerate),
    };

    // Nothing to list. Only a bare repo with no linked worktrees reaches this —
    // any other shape has at least a main worktree — and then only when no
    // branch rows were requested or none survived filtering. There is no table
    // to render (a lone header would be noise, and stdout must stay empty for
    // `wt list | …`), so the state goes to stderr and the collection phases
    // below are skipped entirely.
    //
    // `--format json` still owes its consumer a payload, so the empty
    // `ListData` returns either way; the caller prints `[]` or an envelope with
    // `items: []`. The narration is table-only: JSON says the same thing on
    // stdout, and the picker owns the terminal while collect runs.
    if all_items.is_empty() {
        if render_table {
            eprintln!("{}", info_message("No worktrees"));
            // A `git clone --bare` reaches this with its branches intact, and
            // `--create` on one of those errors; point at what the repo has.
            let hint = if repo.local_branches()?.is_empty() {
                cformat!("To create a worktree, run <underline>wt switch --create <<branch>></>")
            } else {
                cformat!(
                    "To see the branches, run <underline>wt list --branches</>; to check one out, run <underline>wt switch <<branch>></>"
                )
            };
            eprintln!("{}", hint_message(hint));
        }
        return Ok(Some(super::model::ListData {
            items: Vec::new(),
            custom_columns,
            collected,
        }));
    }

    // The picker primes its CI cells from the local cache so the column paints
    // instantly, then the live `CiStatus` task (which the picker keeps — see
    // `handle_picker`) overwrites each cell as results stream in. Uncached rows
    // stay pending until the fetch reports, exactly like the other progressive
    // columns. `wt list` drives its progressive render through `progressive_state`,
    // not a handler, so the prime is picker-only.
    if progressive_handler.is_some() {
        super::ci_status::populate_from_cache(repo, &mut all_items);
    }

    // CI column width hint: the largest PR/MR number any previous fetch saw
    // (one small file read — cheap enough for the pre-skeleton budget, and
    // the skeleton can't size the column without it). Whatever fetch wrote a
    // cache entry also ratcheted this maximum, so the hint already covers any
    // number the prime above reads back.
    let max_pr_number = tasks
        .contains(&TaskKind::CiStatus)
        .then(|| super::ci_status::MaxPrNumber::read(repo))
        .flatten();

    // Calculate layout from items (worktrees, local branches, and remote branches).
    // The picker passes an explicit width because the list only gets part of the
    // terminal — the rest belongs to the preview pane — and takes its rows
    // link-free (see `LinkStyle::Unlinked`).
    let width = list_width.or_else(terminal_width).unwrap_or(usize::MAX);
    let destination = if progressive_handler.is_some() {
        super::layout::Destination::picker(width)
    } else {
        super::layout::Destination::terminal(width)
    };
    let layout = super::layout::calculate_layout_with_width(
        &all_items,
        &tasks,
        destination,
        &main_worktree_path,
        super::layout::ColumnSelection {
            custom: &custom_columns,
            selected: (!selected_columns.is_empty()).then_some(selected_columns.as_slice()),
        },
        super::layout::RepoFacts {
            // O(1) off the bulk config map, no fork. With no remote no branch
            // can track one, so `Remote⇅` drops instead of holding a blank
            // column open ahead of Path, Commit, Age and Message.
            has_remote: repo.primary_remote().is_ok(),
            url_template: url_template.as_deref(),
            max_pr_number,
        },
    );

    // Single-line invariant: with no detectable width, an unlimited width
    // keeps rows untruncated rather than wrapping at a guessed width
    let width = terminal_width();
    let max_width = width.unwrap_or(usize::MAX);

    // Create collection options from the planned task set. `integration_targets`
    // is patched in after the parallel phase below extracts it — at this
    // point we haven't yet resolved it, but task spawning doesn't happen
    // until the work-item generation phase below, so late population is safe.
    let mut options = CollectOptions {
        tasks,
        url_template: url_template.clone(),
        llm_command,
        default_branch: default_branch.clone(),
        integration_targets: None,
        snapshot: None,
        needs_mtime,
    };

    // Track expected results per item - populated as spawns are queued
    let expected_results = std::sync::Arc::new(ExpectedResults::default());
    let mut footer_base = super::SummaryMetrics::from_items(&all_items)
        .inventory_parts(show_branches || show_remotes)
        .join(", ");

    // Track which placeholder rendering currently uses. Progressive renderers
    // (table or picker) start blank so commands that finish under
    // `PLACEHOLDER_REVEAL_DELAY` never flash the `·` loading indicator; the
    // reveal event below promotes it to [`super::render::PLACEHOLDER`].
    // Non-progressive callers (e.g. JSON, buffered table) render once at the
    // end and use the dot directly.
    let progressive_active = show_progress || progressive_handler.is_some();
    let mut placeholder: &'static str = if progressive_active {
        super::render::PLACEHOLDER_BLANK
    } else {
        super::render::PLACEHOLDER
    };

    // Create progressive table if showing progress.
    let mut progressive_table = if show_progress {
        // Build skeleton rows for both worktrees and branches
        // All items need skeleton rendering since computed data (timestamp, ahead/behind, etc.)
        // hasn't been loaded yet. Using format_list_item_line would show default values like "55y".
        let skeletons: Vec<String> = all_items
            .iter()
            .map(|item| layout.render_skeleton_row(item, placeholder).render())
            .collect();

        let mut table = ProgressiveTable::new(
            layout.format_header_line(),
            skeletons,
            String::new(),
            max_width,
        );
        let visible_rows = table.visible_row_count();
        if visible_rows < all_items.len() {
            footer_base = format!(
                "{footer_base} — first {visible_rows} of {} shown",
                all_items.len()
            );
        }
        table.update_footer(format_loading_footer(&footer_base, None));
        table.render_skeleton()?;
        worktrunk::trace::instant("Skeleton rendered");
        Some(table)
    } else {
        None
    };

    // Deliver the skeleton to the picker handler. Rendered strings use the
    // blank placeholder so skim's initial render mirrors the `wt list`
    // pre-reveal look.
    if let Some(handler) = progressive_handler.as_ref() {
        let skeletons: Vec<String> = all_items
            .iter()
            .map(|item| layout.render_skeleton_row(item, placeholder).render())
            .collect();
        handler.on_skeleton(
            all_items.clone(),
            skeletons,
            layout.render_header_line(),
            layout.column_grid(),
        );
        // Hand the picker the layout so `alt-x` can render a `/ branch` row on
        // this same grid without re-collecting. No-op for non-picker handlers.
        handler.provide_layout(&layout);
        // Mirror the `wt list` progressive-table marker so `wt-perf phases`
        // sees the same boundary across both commands.
        worktrunk::trace::instant("Skeleton rendered");
    }

    /// Delay before the `·` loading indicator replaces blank placeholders.
    /// Tuned so commands that finish promptly never flash the dots.
    /// Overridable at runtime via `WORKTRUNK_PLACEHOLDER_REVEAL_MS` (milliseconds)
    /// for interactive testing — useful to inflate the delay high enough to see
    /// the reveal visually (e.g. `WORKTRUNK_PLACEHOLDER_REVEAL_MS=2000 wt list`).
    const PLACEHOLDER_REVEAL_DELAY: std::time::Duration = std::time::Duration::from_millis(200);
    let reveal_delay = std::env::var("WORKTRUNK_PLACEHOLDER_REVEAL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(std::time::Duration::from_millis)
        .unwrap_or(PLACEHOLDER_REVEAL_DELAY);
    let placeholder_reveal_at = std::time::Instant::now() + reveal_delay;

    // Early exit for benchmarking skeleton render time / progressive
    // time-to-first-output. Buffered/piped TTFP continues to the first real
    // table write below, because there is no skeleton output in that mode.
    if std::env::var_os("WORKTRUNK_SKELETON_ONLY").is_some()
        || (std::env::var_os("WORKTRUNK_FIRST_OUTPUT").is_some()
            && (show_progress || progressive_handler.is_some()))
    {
        return Ok(None);
    }

    // === Post-skeleton computations (deferred to minimize time-to-skeleton) ===
    //
    // These operations run in parallel using rayon::scope with single-level parallelism.
    // See module docs for the timing diagram.

    // Collect worktree paths for fsmonitor starts (macOS only, fast, no git commands).
    // Git's builtin fsmonitor has race conditions under parallel load - pre-starting
    // daemons before parallel operations avoids hangs.
    #[cfg(target_os = "macos")]
    let fsmonitor_worktrees: Vec<_> = if repo.is_builtin_fsmonitor_enabled() {
        sorted_worktrees
            .iter()
            .map(|(wt, _)| *wt)
            .filter(|wt| !wt.is_prunable())
            .collect()
    } else {
        vec![]
    };
    #[cfg(not(target_os = "macos"))]
    let fsmonitor_worktrees: Vec<&WorktreeInfo> = vec![];

    // Single-level parallelism: all spawns in one rayon::scope.
    // See: https://gitlab.com/gitlab-org/git/-/merge_requests/148 (scalar's fsmonitor workaround)
    // See: https://github.com/jj-vcs/jj/issues/6440 (jj hit same fsmonitor issue)
    let previous_branch_cell: OnceCell<Option<String>> = OnceCell::new();
    let snapshot_cell: OnceCell<Option<std::sync::Arc<worktrunk::git::RefSnapshot>>> =
        OnceCell::new();

    rayon::scope(|s| {
        // Previous branch lookup (for gutter symbol)
        s.spawn(|_| {
            let _ = previous_branch_cell.set(repo.switch_previous());
        });

        // The rest of this scope — the ref snapshot, the ahead-behind priming,
        // and the worktree path caches and fsmonitor starts — prepares for the
        // tasks. An empty plan (`--minimal`, or a `[list] columns` selection of
        // identity columns) skips it.
        if options.tasks.is_empty() {
            return;
        }

        // Build the ref snapshot from the branch inventories (J1 scanned the
        // locals, and the remotes when rows show them), so tasks resolve
        // refs to the same SHAs the rows were built from. When
        // default_branch is known and the per-base ahead-behind cache
        // doesn't already cover the branches, add one `for-each-ref
        // %(ahead-behind:BASE)` walk (scoped to the cold subset; warm runs
        // do neither).
        //
        // TODO(ahead-behind-pool): the `%(ahead-behind)` walk that runs
        // here on a cold cache is serial — it blocks this scope, and the
        // big task pool can't open until it returns. Nothing downstream of
        // work-item generation actually needs the ahead/behind *counts*
        // (only the per-row ahead/behind task reads them, and it has a
        // per-SHA fallback) — work-item generation needs only the ref
        // SHAs from the inventories. So the walk could become a single
        // work item in the pool, overlapping the other ~N workers, instead
        // of a serial prelude. That needs an inter-task dependency (the
        // per-row tasks would wait on it, or it would emit their results
        // directly) — the work-item model has none today.
        s.spawn(|_| {
            let snap = repo
                .inventory_snapshot(default_branch.as_deref())
                .ok()
                .map(std::sync::Arc::new);
            let _ = snapshot_cell.set(snap);
        });

        // Prime the `ahead-behind/` SHA-cache for the `Remote⇅` column,
        // pairing each local branch with its configured upstream. Mirrors
        // the `^↕` priming inside `inventory_snapshot`, but
        // per-upstream-group instead of single-base: one serial
        // `for-each-ref %(ahead-behind:UPSTREAM_SHA)` walk per unique
        // upstream that's both cold and above the same threshold. It reads
        // the same inventories as the snapshot, so it runs beside it.
        //
        // Scope to branches that will actually render an Upstream-task
        // row: with `--branches` that's every local; without it that's
        // just the worktree-attached subset. Otherwise plain `wt list` on a
        // repo with many stale tracking branches would block the worker
        // pool on a serial batch for rows nobody sees.
        s.spawn(|_| {
            if let (Ok(all_locals), Ok(remotes)) = (repo.local_branches(), repo.remote_branches()) {
                let filtered_locals: Vec<LocalBranch>;
                let candidates: &[LocalBranch] = if show_branches {
                    all_locals
                } else {
                    filtered_locals = all_locals
                        .iter()
                        .filter(|b| worktree_branches.contains(b.name.as_str()))
                        .cloned()
                        .collect();
                    &filtered_locals
                };
                repo.prime_upstream_ahead_behind_cache(candidates, remotes);
            }
        });

        // Seed root/git-dir for every worktree from the list we already
        // fetched, so the per-worktree tasks don't each fork `git rev-parse
        // --show-toplevel` / `--git-dir`. Post-skeleton, because only the
        // fsmonitor probes and the worker-pool tasks consume these (the
        // pre-skeleton current-worktree probe uses the prewarmed
        // discovery-worktree root); in this scope, because the fs reads then
        // overlap the ref snapshot instead of delaying it.
        //
        // The fsmonitor starts (one spawn per worktree) nest under the seed:
        // each probe reads its worktree's git dir, which the seed supplies.
        s.spawn(|s| {
            repo.prime_worktree_path_caches(worktrees);
            for wt in &fsmonitor_worktrees {
                s.spawn(|_| {
                    repo.start_fsmonitor_daemon_at(&wt.path);
                });
            }
        });
    });

    // Extract results from cells
    let previous_branch = previous_branch_cell.into_inner().flatten();
    let snapshot = snapshot_cell.into_inner().flatten();

    // Resolve integration targets from the snapshot. Same OR semantics
    // as `Repository::integration_reason` (`primary` + optional
    // `secondary` only in the diverged case).
    let integration_targets = snapshot
        .as_deref()
        .and_then(|s| repo.integration_targets(s));

    // Seed the repo-wide comparison-base cache from this snapshot so the
    // diff/summary preview panes reuse this ref scan instead of capturing their
    // own. They run on `repo` (`wt list --full`'s summary column) or a clone of
    // it (the picker's panes), both sharing this `Arc<RepoCache>`.
    if let Some(s) = snapshot.as_deref() {
        repo.prime_comparison_base(s);
    }

    // Patch integration_targets and snapshot into options. When
    // default_branch is None (unset or stale), null integration_targets
    // out — tasks otherwise see a target derived from the stale value
    // and emit "ambiguous argument" noise.
    options.integration_targets = options
        .default_branch
        .as_ref()
        .and(integration_targets.clone());
    options.snapshot = snapshot;

    // Update is_previous on items: the worktree `wt switch -` returns to,
    // by its recorded path, or else every worktree of the previous branch.
    let previous_path = repo
        .switch_previous_worktree()
        .ok()
        .flatten()
        .map(|(path, _)| path);
    for item in &mut all_items {
        let is_previous = match &previous_path {
            Some(path) => item.worktree_path() == Some(path.as_path()),
            None => previous_branch.is_some() && item.branch() == previous_branch.as_deref(),
        };
        if is_previous && let Some(wt_data) = item.worktree_data_mut() {
            wt_data.is_previous = true;
        }
    }

    // Populate commit data on every item directly from the pre-skeleton batch
    // map. No per-SHA recovery — if the batch failed, the warning printed above
    // is the user-visible signal and Age/Message cells render their placeholder.
    //
    // The timestamp/message bundle is skipped for prunable rows to match the old
    // task-queue UX where probes against a missing worktree dir failed.
    // `short_sha` came off the same map before the skeleton (see above) and
    // covers prunable rows too, being a pure SHA derivation that never touches
    // the worktree directory.
    for item in &mut all_items {
        if item.worktree_data().is_some_and(|d| d.is_prunable()) {
            continue;
        }
        let Some((_, timestamp, commit_message)) = commit_details_map.get(item.head()) else {
            continue;
        };
        item.commit = Some(CommitDetails {
            timestamp: *timestamp,
            commit_message: commit_message.clone(),
        });
    }

    // No need to prime any ambient ahead/behind cache here: the snapshot
    // captured above carries the same batched data, and all tasks consume
    // it by SHA.

    // Note: URL template expansion is deferred to work-item generation (in
    // work_items_for_worktree; branch-only rows have no URL), keeping it off
    // the skeleton's critical path.

    // Create channel for task results
    let (tx, rx) = chan::unbounded::<Result<TaskResult, TaskError>>();

    // Collect errors for display after rendering
    let mut errors: Vec<TaskError> = Vec::new();

    // Branch item indices; each item already owns its canonical Git subject.
    let branch_indices: Vec<usize> = (show_branches)
        .then(|| branch_start_idx..branch_start_idx + branches_without_worktrees.len())
        .into_iter()
        .flatten()
        .chain(
            (show_remotes)
                .then(|| remote_start_idx..remote_start_idx + remote_branches.len())
                .into_iter()
                .flatten(),
        )
        .collect();

    // Phase 1: Generate all work items on the main thread. Work item
    // generation is fast (a fixed-size loop per item) and *must* run here
    // because it pre-populates per-item status-feeder sentinels directly on
    // `all_items` — the worker thread can't hold a mutable reference while
    // the drain loop is also mutating items.
    let mut all_work_items = Vec::new();

    // Worktree work items
    for (idx, item) in all_items
        .iter_mut()
        .enumerate()
        .take(sorted_worktrees.len())
    {
        all_work_items.extend(work_items_for_worktree(
            repo,
            idx,
            &options,
            &expected_results,
            &tx,
            item,
        ));
    }

    // Branch work items (local + remote)
    for item_idx in branch_indices {
        all_work_items.extend(work_items_for_branch(
            repo,
            item_idx,
            &options,
            &expected_results,
            &mut all_items[item_idx],
        ));
    }

    // Sort work items: network tasks last to avoid blocking local operations.
    // Stable, so rows keep display order within each class.
    all_work_items.sort_by_key(|item| item.kind.is_network());

    // Phase 2: Execute all work items in a single Rayon pool on a worker
    // thread. Flat parallelism avoids nested-Rayon deadlocks, and the
    // worker-thread split lets the drain loop start consuming results on
    // the main thread immediately.
    let tx_worker = tx.clone();
    worktrunk::trace::instant("Spawning worker thread");
    std::thread::spawn(move || {
        worktrunk::trace::instant("Parallel execution started");
        // Run on the dedicated `COLLECT_POOL` so the blocking git subprocess
        // tasks leave the global pool free for skim's per-keystroke matcher
        // when the picker is open. See `COLLECT_POOL`. `par_bridge` hands
        // items out in queue order (see "Task ordering" above).
        COLLECT_POOL.install(|| {
            all_work_items.into_iter().par_bridge().for_each(|item| {
                let result = item.execute();
                let _ = tx_worker.send(result);
            });
        });
    });

    // Drop the original sender so drain_results knows when all spawned threads are done
    drop(tx);

    // Workers are running now — paint the commit-derived columns (Age,
    // Message) while the git subprocesses spin up. They carry no task, so
    // without this they'd sit on the skeleton placeholder until the row's
    // first task result happened to redraw it, lagging behind the slower
    // task-driven columns (and the cache-warm Summary preview, the symptom
    // this addresses). Spawning the workers first means the slow git work (the
    // long pole) isn't delayed by this paint, and reading `all_items` here is
    // race-free: the worker thread only sends results through the channel —
    // the drain below is the sole `all_items` mutator and hasn't started. The
    // paint still lands before the drain renders any result, so Age/Message
    // reach the screen ahead of every task-driven column. `render_skeleton_row`
    // fills them from `item.commit` while each task column keeps its blank
    // placeholder.
    if progressive_table.is_some() || progressive_handler.is_some() {
        let commit_rows: Vec<String> = all_items
            .iter()
            .map(|item| layout.render_skeleton_row(item, placeholder).render())
            .collect();
        if let Some(table) = progressive_table.as_mut() {
            table.update_footer(format_loading_footer(
                &footer_base,
                Some((0, expected_results.count())),
            ));
            for (idx, row) in commit_rows.iter().enumerate() {
                table.update_row(idx, row.clone());
            }
            if let Err(e) = table.flush() {
                tracing::debug!(error = %e, "Progressive table commit-column paint flush failed: {}", e);
            }
        }
        if let Some(handler) = progressive_handler.as_ref() {
            handler.repaint_rows(commit_rows);
        }
    }

    // Drain task results with conditional progressive rendering.
    //
    // Progressive mutable state (table, row cache, counters) is owned by a
    // `RefCell` so the event callback (handling results, the one-shot 200ms
    // reveal, and stall hints) can mutate it. Events never run concurrently —
    // they fire between channel recvs — so the runtime borrow checks are an
    // invariant formalism, never a source of panics.
    // Table-specific state: footer progress counter, overflow guard,
    // first-result tracing. `ProgressiveTable` itself owns stdout so the
    // whole thing is local and non-`Send`.
    struct ProgressiveState {
        table: ProgressiveTable,
        completed_results: usize,
        progress_overflow: bool,
        first_result_traced: bool,
    }

    let n_items = all_items.len();
    let progressive_state = progressive_table.take().map(|table| {
        std::cell::RefCell::new(ProgressiveState {
            table,
            completed_results: 0,
            progress_overflow: false,
            first_result_traced: false,
        })
    });
    let mut has_data = vec![false; n_items];

    let drain_deadline =
        collect_deadline.unwrap_or_else(|| std::time::Instant::now() + results::DRAIN_TIMEOUT);

    // Reveal fires only when a downstream consumer is listening.
    let reveal_at = (progressive_state.is_some() || progressive_handler.is_some())
        .then_some(placeholder_reveal_at);

    let primary_target = options
        .integration_targets
        .as_ref()
        .map(|t| t.primary.as_str());

    let drain_outcome = drain_results(
        rx,
        &mut all_items,
        &mut errors,
        &expected_results,
        drain_deadline,
        primary_target,
        |event| {
            let total_results = expected_results.count();

            match event {
                results::DrainEvent::Result { item_idx, item } => {
                    has_data[item_idx] = true;

                    // JSON and buffered-table modes render once at the end,
                    // not per-result.
                    if progressive_state.is_none() && progressive_handler.is_none() {
                        return;
                    }

                    // `update_row` and the picker handler both write through
                    // an idempotent slot (terminal line / `Mutex<String>`),
                    // so forwarding every result without dedup is safe; the
                    // table dedups internally against its previous render.
                    let rendered = layout.format_list_item_line(item, placeholder);

                    if let Some(state_cell) = progressive_state.as_ref() {
                        let mut s = state_cell.borrow_mut();
                        if !s.first_result_traced {
                            s.first_result_traced = true;
                            worktrunk::trace::instant("First result received");
                        }

                        s.completed_results += 1;
                        debug_assert!(
                            s.completed_results <= total_results,
                            "completed ({}) > expected ({}): task result sent without registering expectation",
                            s.completed_results,
                            total_results
                        );
                        if s.completed_results > total_results {
                            s.progress_overflow = true;
                        }

                        let footer_msg = format_loading_footer(
                            &footer_base,
                            Some((s.completed_results, total_results)),
                        );
                        s.table.update_footer(footer_msg);
                        s.table.update_row(item_idx, rendered.clone());

                        if let Err(e) = s.table.flush() {
                            tracing::debug!(error = %e, "Progressive table flush failed: {}", e);
                        }
                    }

                    if let Some(handler) = progressive_handler.as_ref() {
                        handler.on_update(item_idx, rendered, item);
                    }
                }
                results::DrainEvent::Reveal { items } => {
                    placeholder = super::render::PLACEHOLDER;
                    let updates = render_reveal(&has_data, items, &layout, placeholder);

                    if let Some(state_cell) = progressive_state.as_ref() {
                        let mut s = state_cell.borrow_mut();
                        for (idx, line) in updates.iter().enumerate() {
                            s.table.update_row(idx, line.clone());
                        }
                        if let Err(e) = s.table.flush() {
                            tracing::debug!(error = %e, "Progressive table reveal flush failed: {}", e);
                        }
                    }

                    if let Some(handler) = progressive_handler.as_ref() {
                        handler.repaint_rows(updates);
                    }
                }
                results::DrainEvent::Stall {
                    pending_count,
                    first_kind,
                    first_name,
                } => {
                    // No task has completed for at least `STALL_TIMINGS.threshold`.
                    // Name the signal (silence) rather than claiming "stalled":
                    // the event fires on any 5s lull and reports outstanding
                    // work, not a root cause.
                    if let Some(state_cell) = progressive_state.as_ref() {
                        let mut s = state_cell.borrow_mut();
                        let footer_msg = format_stall_footer(
                            &footer_base,
                            s.completed_results,
                            total_results,
                            pending_count,
                            first_kind,
                            first_name,
                        );
                        if s.table.update_footer(footer_msg)
                            && let Err(e) = s.table.flush()
                        {
                            tracing::debug!(error = %e, "Progressive table flush failed: {}", e);
                        }
                    }
                    // Picker has no stall UI; per-update repaints keep it
                    // responsive without a stall message.
                }
            }
        },
        reveal_at,
    );
    worktrunk::trace::instant("All results drained");

    // Extract progressive state back out. `progressive_table` is re-bound so
    // post-drain code (finalize / error rendering) works unchanged.
    let (progressive_table, progress_overflow) = match progressive_state {
        Some(cell) => {
            let s = cell.into_inner();
            (Some(s.table), s.progress_overflow)
        }
        None => (None, false),
    };
    // Force the dot for any post-drain render. The reveal event only fires
    // once the 200ms deadline has passed; if every result arrives before
    // then, the closure left `placeholder` on `PLACEHOLDER_BLANK`, and the
    // final table / finalize / timeout paths must not inherit that.
    placeholder = super::render::PLACEHOLDER;

    // Handle timeout if it occurred. Budget-based deadlines
    // (collect_deadline) are intentional truncation — don't warn. Only
    // warn for the default DRAIN_TIMEOUT (120s), which indicates a hung
    // command.
    handle_drain_timeout(drain_outcome, collect_deadline, &emit_warning);

    // The drain calls `refresh_status_symbols` after every *successful*
    // result, but items with zero successful results (all tasks errored
    // or timed out) never hit that path. Sweep every item so that
    // synchronously-derivable gates (worktree_state from metadata,
    // pre-seeded main_state for unborn/prunable items) still materialize.
    // The call is idempotent — already-resolved gates are skipped.
    for item in all_items.iter_mut() {
        item.refresh_status_symbols(primary_target);
    }

    let timed_out_count = errors.iter().filter(|e| e.is_timeout()).count();

    let table_render = render_table.then(|| {
        let cache_path = (width.is_some()
            && layout
                .columns
                .iter()
                .any(|column| column.kind == super::columns::ColumnKind::Status))
        .then(|| super::status_explanations_path(repo));
        let previous: super::ShownExplanations = cache_path
            .as_deref()
            .and_then(worktrunk::cache::read_json)
            .unwrap_or_default();
        let mut shown = previous.clone();
        let summary = super::format_summary_message(
            &all_items,
            show_branches || show_remotes,
            &layout.hidden_columns,
            timed_out_count,
            cache_path.as_ref().map(|_| &mut shown),
            width,
        );
        TableRenderPlan {
            progressive_table,
            header: layout.format_header_line(),
            rows: all_items
                .iter()
                .map(|item| layout.format_list_item_line(item, placeholder))
                .collect(),
            summary,
            shown_explanations: cache_path
                .filter(|_| previous != shown)
                .map(|path| (path, shown)),
        }
    });

    if let Some(table_render) = table_render
        && table_render.render()?
    {
        return Ok(None);
    }

    // Status symbols are now computed during data collection (both modes), no fallback needed

    // Display collection errors/warnings (after table rendering)
    // Filter out timeout errors - they're shown in the summary footer
    let non_timeout_errors: Vec<_> = errors.iter().filter(|e| !e.is_timeout()).collect();

    if !non_timeout_errors.is_empty() || progress_overflow {
        let mut warning_parts = Vec::new();

        if !non_timeout_errors.is_empty() {
            // Sort for deterministic output (tasks complete in arbitrary order)
            let mut sorted_errors = non_timeout_errors;
            sorted_errors.sort_by_key(|e| (e.item_idx, e.kind));
            let error_lines: Vec<String> = sorted_errors
                .iter()
                .map(|error| {
                    let name = all_items[error.item_idx].branch_name();
                    format_task_failure(name, error.kind, &error.message)
                })
                .collect();
            let count = sorted_errors.len();
            let plural = if count == 1 { "" } else { "s" };
            warning_parts.push(format!(
                "{count} task{plural} failed:\n{}",
                format_with_gutter(&error_lines.join("\n"), None)
            ));
        }

        if progress_overflow {
            // Defensive: should never trigger now that immediate URL sends register expectations,
            // but kept to detect future counting bugs
            warning_parts.push("Progress counter overflow (completed > expected)".to_string());
        }

        let warning = warning_parts.join("\n");
        emit_warning(warning_message(&warning).to_string());

        // Show issue reporting hint (free function - doesn't collect diagnostic data)
        emit_warning(hint_message(crate::diagnostic::issue_hint()).to_string());
    }

    // Populate display fields for all items (used by JSON output and statusline)
    for item in &mut all_items {
        item.finalize_display();
    }

    // all_items now contains both worktrees and branches (if requested)
    let items = all_items;

    // Table rendering complete:
    // - `RenderTarget::Table { progressive: true }`: rows morphed in place,
    //   footer became summary
    // - `RenderTarget::Table { progressive: false }`: rendered final table
    // - `RenderTarget::Json`: no stdout rendering; data returned for the
    //   caller to serialize (`wt list --format=json`) or feed into its own
    //   UI (picker via `progressive_handler`)
    worktrunk::trace::instant("List collect complete");

    // Fire `on_collect_complete` after the row pipeline has fully torn
    // down. The picker handler uses this to spawn bulk preview pre-compute
    // for items 1..N without contending with row tasks. No-op for
    // non-picker callers (default trait impl).
    if let Some(handler) = progressive_handler.as_ref() {
        handler.on_collect_complete();
    }

    Ok(Some(super::model::ListData {
        items,
        custom_columns,
        collected,
    }))
}

// ============================================================================
// Sorting Helpers
// ============================================================================

/// Sort items by timestamp descending using the pre-fetched commit-details map.
fn sort_by_timestamp_desc_with_cache<T, F>(
    items: Vec<T>,
    commit_details: &std::collections::HashMap<String, (String, i64, String)>,
    get_sha: F,
) -> Vec<T>
where
    F: Fn(&T) -> &str,
{
    // Embed timestamp in tuple to avoid parallel Vec and index lookups
    let mut with_ts: Vec<_> = items
        .into_iter()
        .map(|item| {
            let ts = commit_details
                .get(get_sha(&item))
                .map_or(0, |(_, ts, _)| *ts);
            (item, ts)
        })
        .collect();
    with_ts.sort_by_key(|(_, ts)| std::cmp::Reverse(*ts));
    with_ts.into_iter().map(|(item, _)| item).collect()
}

/// Sort worktrees: current first, main second, then by timestamp descending.
/// Uses the pre-fetched commit-details map for efficiency.
///
/// `main_worktree_id` is `None` when the repo has no main worktree (a bare repo
/// with no worktree on the default branch); the middle tier is then simply empty.
fn sort_worktrees_with_cache<'a>(
    mut worktrees: Vec<(&'a WorktreeInfo, WorktreeRef)>,
    main_worktree_id: Option<&WorktreeId>,
    current_worktree_id: Option<&WorktreeId>,
    commit_details: &std::collections::HashMap<String, (String, i64, String)>,
) -> Vec<(&'a WorktreeInfo, WorktreeRef)> {
    worktrees.sort_by_key(|(wt, worktree_ref)| {
        let priority = if current_worktree_id == Some(worktree_ref.id()) {
            0 // Current first
        } else if main_worktree_id == Some(worktree_ref.id()) {
            1 // Main second
        } else {
            2 // Rest by timestamp
        };
        let ts = commit_details.get(&wt.head).map_or(0, |(_, ts, _)| *ts);
        (priority, std::cmp::Reverse(ts))
    });
    worktrees
}

// ============================================================================
// Public API for single-worktree collection (used by statusline)
// ============================================================================

/// Build a ListItem for a single worktree with identity fields only.
///
/// Computed fields (counts, diffs, CI) are left as None. Use `populate_item()`
/// to fill them in.
pub fn build_worktree_item(
    wt: &WorktreeInfo,
    is_main: bool,
    is_current: bool,
    is_previous: bool,
) -> ListItem {
    ListItem::new_worktree(
        wt.worktree_ref(),
        WorktreeData::from_worktree(wt, is_main, is_current, is_previous),
    )
}

/// Populate computed fields for items in parallel (blocking).
///
/// Spawns parallel git operations and collects results. Modifies items in place
/// with: commit details, ahead/behind, diffs, upstream, CI, etc.
///
/// # Parameters
/// - `repo`: Repository handle (cloned into background thread, shares cache via Arc)
///
/// This is the blocking version used by statusline. For progressive rendering
/// with callbacks, see the `collect()` function.
pub fn populate_item(
    repo: &Repository,
    item: &mut ListItem,
    mut options: CollectOptions,
) -> anyhow::Result<()> {
    // Mirror `collect()`: statusline has a separate entry point but runs the
    // same object-writing merge/conflict probes.
    let redirected = repo.redirect_objects_for_observation()?;
    let repo = &redirected;

    // Populate commit data directly. The main `collect()` path batches this
    // across all items pre-skeleton; the single-item statusline path has no
    // such batch, so fetch the one SHA here. Skip null OIDs (unborn branches).
    // Silent on batch failure: the statusline is a compact prompt element with
    // no room for warnings, and `commit.message` / `commit.timestamp` fall
    // through to their defaults.
    //
    // `short_sha` populates for every row (including prunable). The
    // timestamp/message bundle is skipped for prunable rows to match the old
    // task-queue UX where probes against a missing worktree dir failed.
    let is_prunable = item.worktree_data().is_some_and(|d| d.is_prunable());
    if item.head() != worktrunk::git::NULL_OID
        && let Ok(map) = repo.commit_details_many(&[item.head()])
        && let Some((short_sha, timestamp, commit_message)) = map.get(item.head())
    {
        item.short_sha = short_sha.clone();
        if !is_prunable {
            item.commit = Some(CommitDetails {
                timestamp: *timestamp,
                commit_message: commit_message.clone(),
            });
        }
    }

    // Extract worktree data (skip if not a worktree item)
    if item.worktree_data().is_none() {
        return Ok(());
    }

    // Populate default_branch / snapshot / integration_targets if the
    // caller didn't. Tasks read these through `TaskContext`; `None`
    // values tell them to skip (see collect()'s stale-default-branch
    // path). Single-item callers like statusline build options via
    // `CollectOptions::for_columns` (these fields start `None`) and expect
    // the repo-derived values.
    if options.default_branch.is_none() {
        options.default_branch = repo.default_branch();
    }
    if options.snapshot.is_none() {
        // Statusline needs one row. Avoid the list path's repo-wide
        // `for-each-ref %(ahead-behind:BASE)` prelude here; the
        // AheadBehind/Upstream tasks already have cached per-pair
        // fallbacks that do work only for this item.
        options.snapshot = repo.capture_refs().ok().map(std::sync::Arc::new);
    }
    if options.integration_targets.is_none() {
        options.integration_targets = options
            .snapshot
            .as_deref()
            .and_then(|s| repo.integration_targets(s));
    }

    // Create channel for task results
    let (tx, rx) = chan::unbounded::<Result<TaskResult, TaskError>>();

    // Track expected results (populated at spawn time)
    let expected_results = Arc::new(ExpectedResults::default());

    // Collect errors (logged silently for statusline)
    let mut errors: Vec<TaskError> = Vec::new();

    // Generate work items on the main thread so the item can be seeded
    // with sentinels for skipped tasks (see `work_items_for_worktree`).
    let mut work_items = work_items_for_worktree(
        repo,
        0, // Single item, always index 0
        &options,
        &expected_results,
        &tx,
        item,
    );

    // Sort: network tasks last
    work_items.sort_by_key(|w| w.kind.is_network());

    // Spawn collection in background thread (executes only). Route through
    // `COLLECT_POOL` for consistency with the multi-item path, though a single
    // item never floods the global pool.
    std::thread::spawn(move || {
        COLLECT_POOL.install(|| {
            work_items.into_par_iter().for_each(|w| {
                let result = w.execute();
                let _ = tx.send(result);
            });
        });
    });

    // Drain task results (blocking until complete). `drain_results`
    // writes each result onto the item and calls `refresh_status_symbols`
    // after every write, so the callback here is just a no-op — there is
    // no progressive table to refresh on the statusline path.
    let drain_outcome = drain_results(
        rx,
        std::slice::from_mut(item),
        &mut errors,
        &expected_results,
        std::time::Instant::now() + results::DRAIN_TIMEOUT,
        options
            .integration_targets
            .as_ref()
            .map(|t| t.primary.as_str()),
        |_event| {},
        None,
    );

    // Handle timeout (silent for statusline - just log it)
    if let DrainOutcome::TimedOut { received_count, .. } = drain_outcome {
        tracing::warn!(
            count = received_count,
            "populate_item timed out after {}s ({received_count} results received)",
            results::DRAIN_TIMEOUT.as_secs()
        );
    }

    // Log errors silently (statusline shouldn't spam warnings)
    if !errors.is_empty() {
        tracing::warn!(
            count = errors.len(),
            "populate_item had {} task errors",
            errors.len()
        );
        for error in &errors {
            let kind_str: &'static str = error.kind.into();
            tracing::debug!(
                item = error.item_idx,
                kind = %kind_str,
                error = %error.message,
                "  - item {}: {} ({})",
                error.item_idx,
                kind_str,
                error.message
            );
        }
    }

    // Ensure status symbols are refreshed even if all tasks errored
    // (the drain only calls refresh on the success path).
    item.refresh_status_symbols(
        options
            .integration_targets
            .as_ref()
            .map(|t| t.primary.as_str()),
    );

    // Populate display fields (including status_line for statusline command)
    item.finalize_display();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ansi_str::AnsiStr;
    use insta::assert_snapshot;

    #[test]
    fn test_collect_pool_num_threads_honors_env() {
        // Env var set: defer to Rayon (0 means "read RAYON_NUM_THREADS").
        assert_eq!(collect_pool_num_threads(true), 0);
        // Env var unset: explicit 2× CPU, since Rayon's own default is 1×.
        assert_eq!(collect_pool_num_threads(false), crate::rayon_thread_count());
    }

    #[test]
    fn test_format_stall_footer_single_pending() {
        let rendered = format_stall_footer("3 worktrees", 11, 12, 1, TaskKind::CiStatus, "feat");
        assert_snapshot!(
            rendered.ansi_strip(),
            @"○ 11/12 tasks complete — no recent progress; waiting on CI status for feat — 3 worktrees"
        );
    }

    #[test]
    fn test_format_stall_footer_many_pending() {
        let rendered = format_stall_footer(
            "3 worktrees — first 2 of 3 shown",
            9,
            12,
            3,
            TaskKind::CiStatus,
            "feat",
        );
        assert_snapshot!(
            rendered.ansi_strip(),
            @"○ 9/12 tasks complete — no recent progress; waiting on 3 tasks, including CI status for feat — 3 worktrees — first 2 of 3 shown"
        );
    }

    /// The multi-line git failure the display must preserve: recovery
    /// guidance follows a blank line.
    const INDEX_LOCK_MESSAGE: &str = r"fatal: Unable to create '/repo/.git/index.lock': File exists.

Another git process seems to be running in this repository, e.g.
an editor opened by 'git commit'. Please make sure all processes
are terminated then try again. If it still fails, a git process
may have crashed in this repository earlier:
remove the file manually to continue.";

    /// Single-line git errors stay inline; multi-line ones keep every line
    /// (git's recovery guidance) indented under the label, capped at
    /// `TASK_FAILURE_MESSAGE_MAX_LINES`.
    #[test]
    fn test_format_task_failure() {
        assert_snapshot!(
            format_task_failure("plugins", TaskKind::WorkingTreeDiff, "fatal: bad object HEAD")
                .ansi_strip(),
            @"plugins: working-tree diff (fatal: bad object HEAD)"
        );
        assert_snapshot!(
            format_task_failure("plugins", TaskKind::WorkingTreeConflicts, INDEX_LOCK_MESSAGE)
                .ansi_strip(),
            @r"
        plugins: working-tree conflict check
          fatal: Unable to create '/repo/.git/index.lock': File exists.

          Another git process seems to be running in this repository, e.g.
          an editor opened by 'git commit'. Please make sure all processes
          are terminated then try again. If it still fails, a git process
          may have crashed in this repository earlier:
          remove the file manually to continue.
        "
        );
        assert_snapshot!(
            format_task_failure("plugins", TaskKind::CiStatus, "").ansi_strip(),
            @"plugins: CI status"
        );
        // A crashing task command (e.g. an LLM summary tool's stack trace)
        // is capped rather than flooding the warning block.
        let trace = (0..30)
            .map(|i| format!("at frame {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_snapshot!(
            format_task_failure("plugins", TaskKind::SummaryGenerate, &trace).ansi_strip(),
            @r"
        plugins: summary generation
          at frame 0
          at frame 1
          at frame 2
          at frame 3
          at frame 4
          at frame 5
          at frame 6
          at frame 7
          at frame 8
          at frame 9
          at frame 10
          at frame 11
          … (18 more lines)
        "
        );
        // Whitespace-only interior lines render empty, not as trailing spaces.
        let padded = format_task_failure("plugins", TaskKind::BranchDiff, "a\n   \nb");
        assert!(
            padded.lines().all(|line| line == line.trim_end()),
            "{padded:?}"
        );
        // Exactly one line over the cap pluralizes the elision marker.
        let thirteen = (0..13)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let capped = format_task_failure("plugins", TaskKind::CiStatus, &thirteen);
        let capped = capped.ansi_strip();
        assert!(capped.ends_with("… (1 more line)"), "{capped:?}");
        // One enormous line with no newlines is bounded too — the inline
        // form truncates rather than word-wrapping across dozens of rows.
        let monster = format_task_failure("plugins", TaskKind::CiStatus, &"x".repeat(2_000));
        let monster = monster.ansi_strip();
        assert!(monster.ends_with("…)"), "{monster:?}");
        assert!(
            monster.len() <= TASK_FAILURE_MESSAGE_MAX_COLS + "plugins: CI status ()…".len(),
            "len={}",
            monster.len()
        );
    }

    /// Drain timeout diagnostic without per-item breakdown — the early-exit
    /// path when no items are blocked.
    #[test]
    fn test_format_drain_timeout_diag_no_items() {
        let rendered = format_drain_timeout_diag(7, &[]);
        assert_snapshot!(
            rendered.ansi_strip(),
            @"Listing worktrees timed out after 120s (7 results received)"
        );
    }

    /// `handle_drain_timeout` emits both warning + hint when the default
    /// timeout fires (`collect_deadline: None` + `TimedOut`). Captures
    /// emissions through the closure to avoid touching real stderr.
    #[test]
    fn test_handle_drain_timeout_emits_on_default_timeout() {
        use std::sync::Mutex;
        let captured: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let emit = |line: String| captured.lock().unwrap().push(line);
        let outcome = DrainOutcome::TimedOut {
            received_count: 4,
            items_with_missing: vec![],
        };
        handle_drain_timeout(outcome, None, &emit);
        let lines = captured.lock().unwrap();
        assert_eq!(lines.len(), 2, "expected warning + hint, got: {lines:?}");
        assert!(
            lines[0]
                .ansi_strip()
                .contains("Listing worktrees timed out after"),
            "warning line: {}",
            lines[0]
        );
        assert!(
            lines[1].ansi_strip().contains("re-run with -v"),
            "hint line: {}",
            lines[1]
        );
    }

    /// An explicit `collect_deadline` is intentional truncation — the helper
    /// must stay silent so user-budgeted deadlines don't surface as bugs.
    #[test]
    fn test_handle_drain_timeout_silent_when_deadline_set() {
        use std::sync::Mutex;
        let captured: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let emit = |line: String| captured.lock().unwrap().push(line);
        let outcome = DrainOutcome::TimedOut {
            received_count: 0,
            items_with_missing: vec![],
        };
        let deadline = std::time::Instant::now();
        handle_drain_timeout(outcome, Some(deadline), &emit);
        assert!(
            captured.lock().unwrap().is_empty(),
            "expected no emissions for budgeted deadline"
        );
    }

    /// `Complete` outcomes are the happy path — the helper must stay silent.
    #[test]
    fn test_handle_drain_timeout_silent_on_complete() {
        use std::sync::Mutex;
        let captured: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let emit = |line: String| captured.lock().unwrap().push(line);
        handle_drain_timeout(DrainOutcome::Complete, None, &emit);
        assert!(
            captured.lock().unwrap().is_empty(),
            "expected no emissions for Complete outcome"
        );
    }

    /// With blocked items, the diagnostic appends a gutter listing each
    /// item's missing task kinds. `take(5)` caps the list; cover that here.
    #[test]
    fn test_format_drain_timeout_diag_with_blocked_items() {
        let items = vec![
            MissingResult {
                item_idx: 0,
                name: "feature-a".to_string(),
                missing_kinds: vec![TaskKind::CiStatus, TaskKind::BranchDiff],
            },
            MissingResult {
                item_idx: 1,
                name: "feature-b".to_string(),
                missing_kinds: vec![TaskKind::AheadBehind],
            },
        ];
        let rendered = format_drain_timeout_diag(3, &items);
        assert_snapshot!(
            rendered.ansi_strip(),
            @"
        Listing worktrees timed out after 120s (3 results received); blocked tasks:
          feature-a: CI status, branch diff
          feature-b: ahead/behind counts
        "
        );
    }

    /// More than `MAX_SHOWN` blocked tasks truncate to the first five and
    /// append an "… and N more" line, so the count isn't silently hidden.
    #[test]
    fn test_format_drain_timeout_diag_truncates_blocked_items() {
        let items: Vec<MissingResult> = (0..8)
            .map(|i| MissingResult {
                item_idx: i,
                name: format!("feature-{i}"),
                missing_kinds: vec![TaskKind::AheadBehind],
            })
            .collect();
        let rendered = format_drain_timeout_diag(2, &items);
        assert_snapshot!(
            rendered.ansi_strip(),
            @"
        Listing worktrees timed out after 120s (2 results received); blocked tasks:
          feature-0: ahead/behind counts
          feature-1: ahead/behind counts
          feature-2: ahead/behind counts
          feature-3: ahead/behind counts
          feature-4: ahead/behind counts
          … and 3 more
        "
        );
    }

    /// `render_reveal` picks `format_list_item_line` for rows with data and
    /// `render_skeleton_row` for rows without — the choice is load-bearing
    /// for the picker's partial-row reveal correctness, since the
    /// post-reveal placeholder swap has to reach pending cells without
    /// surfacing seeded defaults like "55y" on rows that haven't received
    /// any task results.
    #[test]
    fn test_render_reveal_picks_renderer_per_row() {
        use super::super::layout::{Destination, LinkStyle, calculate_layout_with_width};
        use super::super::model::ListItem;
        use std::path::Path;

        let items = vec![
            ListItem::new_branch("aaa".into(), "row-zero".into()),
            ListItem::new_branch("bbb".into(), "row-one".into()),
        ];
        let tasks = super::super::columns::all_tasks();
        let layout = calculate_layout_with_width(
            &items,
            &tasks,
            Destination {
                width: 80,
                link_style: LinkStyle::Expanded,
            },
            Path::new("/tmp"),
            super::super::layout::ColumnSelection {
                custom: &[],
                selected: None,
            },
            super::super::layout::RepoFacts {
                has_remote: true,
                url_template: None,
                max_pr_number: None,
            },
        );
        let placeholder = super::super::render::PLACEHOLDER;

        // Row 0 has data → format_list_item_line; row 1 doesn't → skeleton.
        let has_data = vec![true, false];
        let updates = render_reveal(&has_data, &items, &layout, placeholder);
        assert_eq!(updates.len(), 2);
        assert_eq!(
            updates[0],
            layout.format_list_item_line(&items[0], placeholder)
        );
        assert_eq!(
            updates[1],
            layout.render_skeleton_row(&items[1], placeholder).render()
        );
    }
}
