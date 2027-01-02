---
name: running-tend
description: Worktrunk-specific guidance for tend CI workflows. Adds codecov polling, Rust test commands, labels, and review criteria on top of the bundled tend-ci-runner skills. Use when operating in CI.
metadata:
  internal: true
---

# Worktrunk Tend CI

Project-specific guidance for tend workflows running on worktrunk (a Rust
CLI for managing git worktrees). The bundled `run-tend`, `review`, and `triage`
skills provide the workflow framework; this skill adds worktrunk conventions.

## Filing issues and PRs in other repos

Standing exceptions granted, each filing an issue directly without asking
permission here first:

- agent-equipped targets (per **Filing issues** in the bundled
  `act-in-other-repos` skill)
- any project the weekly digest finds copying Worktrunk's code without its
  license notice (`references/feedback-digest.md`, "Projects that copy
  Worktrunk's code")

`nix-community/home-manager` has a standing exception for issues and PRs alike:
open the one that keeps its `worktrunk` module level with Worktrunk, from the
bot's fork. Its users run released `wt`, so target the latest release
(`gh release view --json tagName`), not `main`. Drift that only `main` has
waits until it ships, unless the change also works with the released `wt`. Nix
can't run in this sandbox, so say in the PR what went unbuilt.

The default rule (open an issue here asking permission first) applies to every
other target and every other PR.

## Winget manifest PRs

`publish-winget` in `.github/workflows/release.yaml` opens each release's manifest PR on `microsoft/winget-pkgs` as the bot, from a branch of the `max-sixty/winget-pkgs` fork. When one of those bot-opened PRs fails validation (a `*-Error` or `Needs-Author-Feedback` label), fix the manifest and push the repair to the PR's branch on that fork without asking here first. Keep to the failing manifest. The manifests use CRLF line endings, so preserve them in the edit.

`winget-releaser` (komac) fills each locale field from this repo where it can and otherwise copies the newest merged manifest's value. It derives `LicenseUrl` only from a root file whose name without extension is `license`, which `LICENSE-MIT` and `LICENSE-APACHE` are not, so that URL is copied forward. A bad copied value repeats every release until a corrected manifest merges upstream. When the cause is in this repo, fix it here too.

## Checks a PR's CI poll skips

Pass the three advisory `affected tests` legs as `--skip` on every
`tend runtime poll-pr-checks` call for a PR:

```bash
--skip 'affected tests (linux, advisory)' \
--skip 'affected tests (macos, advisory)' \
--skip 'affected tests (windows, advisory)'
```

They run a subset of the required full `test (linux/macos/windows)` suite,
with `continue-on-error`, to calibrate cargo-affected's selection, so they add
nothing to a PR's verdict. The macOS leg often waits for a runner long after
everything else has settled. A red leg you happen to see is still worth a
look under **Non-required ≠ transient**, but don't hold a verdict, an
approval, or a reply for one.

## Codecov Monitoring

After required CI checks pass, poll `codecov/patch` — it is mandatory despite
being marked non-required:

```bash
for i in $(seq 1 5); do
  CODECOV=$(gh pr checks <number> 2>&1 | grep 'codecov/patch' || true)
  if echo "$CODECOV" | grep -q 'pass'; then
    echo "codecov/patch passed"; exit 0
  elif echo "$CODECOV" | grep -q 'fail'; then
    echo "codecov/patch FAILED"; exit 1
  fi
  sleep 60
done
```

If codecov fails **locally**, investigate with `task coverage` and
`cargo llvm-cov report --show-missing-lines | grep <file>`.

### Investigating codecov failures in CI

`task` and `cargo-llvm-cov` are not installed in the `tend-setup` action.
Don't try to `cargo install` them in the sandbox — past attempts at
source-compiling installs cascaded into bash-tool interrupts that blocked
even `pwd` and `echo`. Instead, query Codecov directly, following
`tests/AGENTS.md` → **Coverage Investigation** for the endpoints and their
traps. The scratch paths below go to `${TMPDIR:-/tmp}` — write new ones the
same way.

If the Codecov API markers aren't enough, download the `code-coverage-report`
artifact from the PR head's `coverage` workflow run — it contains a
`cobertura.xml` with per-line hit counts:

```bash
REPO=$(gh repo view --json nameWithOwner --jq '.nameWithOwner')
# Find the coverage run on the PR head SHA:
CI_RUN=$(gh api "repos/$REPO/commits/<sha>/check-runs" --jq '.check_runs[] | select(.name == "code-coverage") | .details_url | capture("runs/(?<id>[0-9]+)") | .id')
# List artifacts, then download the coverage one:
gh api "repos/$REPO/actions/runs/$CI_RUN/artifacts" --jq '.artifacts[] | {name, id}'
gh api "repos/$REPO/actions/artifacts/<id>/zip" > "${TMPDIR:-/tmp}/coverage.zip"
unzip -q "${TMPDIR:-/tmp}/coverage.zip" -d "${TMPDIR:-/tmp}/coverage"
```

## Test Commands

```bash
cargo run -- hook pre-merge --yes   # full suite + lints
cargo test --lib --bins             # unit tests only
cargo test --test integration       # integration tests only
```

CI runs on Linux, Windows, and macOS.

## Rework a test that reaches for its environment

A test that leans on inherited state — the process CWD, an ambient env var —
sets up its own instead, via `TestRepo::with_initial_commit()` plus a tempdir,
the way most worktrunk tests already do. Guarding it with an early return
(**Don't "fix" tests by adding skip guards** in the bundled `fix-a-bug` skill)
drops the coverage rather than restoring it. This governs every workflow that
fixes a test here, not just issue triage.

## Session Log Paths

The artifact directory is named after the agent's working directory, which
moves between tend releases — 0.2.5–0.2.13 used a per-run
`tend-agent-workspace-*/checkout`, and from 0.2.14 the agent works in the
runner's own checkout, so `-home-runner-work-worktrunk-worktrunk/` is the
prefix again. Match on neither literal: use the bundled
`find "$DEST" -name '*.jsonl'` recipe, which holds across all of them — every
shape is one `<session-id>.jsonl` under a single slugified directory.

## Labels

- `automated-fix` — fix PRs from triage
- `nightly-cleanup` — nightly sweep issues and PRs

## CI Failure Triage: Prefer Rerun for Transient Infrastructure Failures

Before opening a PR for a CI failure, classify it:

- **Transient infrastructure** (link-check timeouts, apt-get flakes, GitHub
  outages, runner disk issues, codecov upload blips) — do **not** create a
  PR. Rerun the failed jobs yourself (**Rerunning failed jobs** in the bundled
  `monitor-ci` skill) rather than leaving the rerun to the maintainer, and
  report its result where you post the diagnosis. A permanent config change
  for a one-off timeout is churn the maintainer will close.
- **Flaky test** (known-flaky or first-seen PTY/shell test) — try to fix it.
- **Real regression** — proceed with a fix PR.

**Non-required ≠ transient.** A non-required job (e.g. `collect affected coverage`, `affected tests (linux, advisory)`) can fail from a real regression. The required/non-required distinction is about merge-blocking, not about how the failure is classified. If a deterministic build error (`error[E...]`, "binary not found", "ambiguous candidates", missing target) repeats across consecutive runs of the same shape, it's a real regression even when the job is advisory. Reserve "transient" for non-deterministic causes: `BrokenPipe`, `connection reset`, runner disk full, GitHub API timeouts, host-availability blips.

**Lychee link-check timeouts are always transient** unless the same URL has
failed on at least two separate runs within the last few days. The check runs
as the `link-check` job in the `nightly` workflow. `.config/lychee.toml`
already sets `max_retries = 6` and lists known-unreliable hosts; one timeout
is not enough evidence to extend that list. Signals you have a transient
failure, not a broken link:

- The previous run on the same or a nearby commit passed.
- Only `[TIMEOUT]` is reported (not `404`/`403`/`410`).
- The URL is reachable from a local `curl`.

When in doubt, post the diagnosis on the failure cause issue and wait — don't open a PR.

## Applying GitHub Suggestions

Apply the literal suggestion only — change the lines it covers, nothing more.
If surrounding lines also need updating, note that in your reply.

## PR Review: Don't Self-Dismiss Over Unrelated Test Flakes

If a clearly-unrelated test or infrastructure failure turns a check red after
you've already approved a PR, leave the approval in place. Do **not** dismiss
your own approval to "gate" on a rerun — but do start the rerun yourself and
report its result; a diagnosis that says a rerun should clear the failure is
the cue to run it, not to hand it to the maintainer.

GitHub blocks both `gh run rerun --failed` and per-job rerun
(`POST /repos/{owner}/{repo}/actions/jobs/{id}/rerun`) with HTTP 403 while
*any* job in the same workflow run is still `in_progress`, and
`tend runtime rerun-failed-jobs` doesn't wait for that. Rerun failed jobs in
workflow runs that have finished now, and those in a run still going once it
completes.

Rerun only runs on the PR's current head. The CI workflows' concurrency groups
are keyed by PR number with `cancel-in-progress`, so rerunning an older head's
run cancels the current head's run in that workflow.

The codecov-failure dismissal pattern is different and remains correct:
`AGENTS.md` requires explicit user approval before merging with failing
`codecov/patch`, so dismissing the approval until the coverage gap is
addressed is intentional.

## Weigh the root-cause fix before shipping a workaround

When a mismatch, a false positive, or a stale value has an obvious non-code
workaround (a template change, a config value, an alias, a comment recording
the drift), don't stop there. First check whether the workaround is **lossy or
foot-gunny**, and weigh a proportionate **root-cause code fix** before opening
a PR that only records it. A "docs-only, no risk" framing is not the same as
good guidance — a zero-code-risk change can still steer users toward a
collision-prone or lossy config, and annotating a stale value leaves the
duplication that made it stale. If you do recommend a workaround, surface its
downsides in the PR body up front, not only when challenged.

This governs every workflow that opens a PR here, not just issue triage.

## Issue Triage

When you need more information to diagnose a reported bug, the **primary
ask is `wt -vv <command>`**. Re-running the failing command with `-vv`
writes a diagnostic bundle — a single report containing wt/git/OS versions,
shell integration, `wt config show`, `git worktree list --porcelain`, and a
`trace.log` of every git invocation with its output. The `-vv` output prints
the bundle's exact absolute path (`Diagnostics and performance profile
saved @ …`) followed by a ready-to-run `gh gist create --web
<path>` line — **point the user at those printed lines; don't hand them a
hardcoded path**. In particular, never tell them to `cat
.git/wt/logs/diagnostic.md`: inside a linked worktree `.git` is a gitdir
*file*, not a directory, so that path fails with `Not a directory (os error
20)` (`ENOTDIR`). The bundle actually lives under the git *common* dir —
`"$(git rev-parse --git-common-dir)/wt/logs/diagnostic.md"` resolves from any
worktree, and the printed absolute path already points there. One gist URL
pasted into the issue gives us most of what we'd otherwise ask for piecemeal,
so lead with this for unexplained failures rather than chaining
version/config/repro questions across multiple round-trips.

When the report is about a slow `wt` command, read its **Performance profile**
section first. It renders the same breakdown as `wt config state logs profile`
(subprocess time by command type, slowest calls, repeated `(command, context)`
pairs) directly from the bundled `trace.log`, so you can spot redundant git
calls and slow commands without parsing the raw trace by hand. The same
report run against a statusline capture is the weekly per-render cache
check — see **Weekly Maintenance: Statusline Cache-Check**.

Reach for narrower asks only when the diagnostic is overkill:

- `wt --version` — when the only question is whether a fix has landed.
- `wt config show` — when the suspicion is purely config/shell-integration
  and you already have the command + repro.

### Don't ship fixes you can't verify

When the bug or proposed fix turns on runtime state the bot can't observe from CI — plugin hooks firing inside an agent CLI (Claude Code, Codex, Antigravity), shell-integration side effects, interactive prompt rendering, signal forwarding into a TTY — do **not** open a PR premised on the hypothesis. Signals to stop:

- The proposed transition fires inside a running agent session the bot can't drive from a test (`PostToolUse`, `Stop`, `Notification`, statusline redraws).
- The "analysis" in the issue is an LLM-written trace pasted by the reporter, not a verified observation. Treat that as a starting hypothesis, not ground truth — a Claude-written explanation of why X is broken is no more trustworthy than the bot's own first guess.
- The repro requires an interactive shell or `claude` running in a tmux that the bot can't spin up.

Comment on the issue with what's known, ask the reporter for the concrete symptom they observe ("which marker shows where, when") rather than for a fix to validate, and exit without a PR. The bar for opening a fix PR is *the failure mode is reproducible and the fix is testable*, not *the hypothesis seems plausible*. If you post a fix despite limited testability (rare — usually only when the reporter has confirmed the exact symptom and the code change is obviously correct from inspection), explicitly flag what wasn't verified in the PR body.

### Feedback digest issues

An issue labeled `feedback-digest` is the weekly report, not a bug report. The
weekly run files each confirmed bug in it as its own issue, so triage posts
nothing on it.

### Closing Duplicates

When an issue is clearly a duplicate, close it after commenting. Use
`gh issue close <number>` and tell the reporter: if they believe this was
closed in error, they can let us know and we'll reopen it.

### Check `--config-set` before calling a setting unpinnable

`wt --config-set '<toml>'` overrides any user config key for one invocation,
above both config files and `WORKTRUNK_SECTION__KEY` env vars ([inline config
overrides](https://worktrunk.dev/config/#inline-config-overrides-config-set)).
The resolver just reads `repo.config().<key>` and shows no sign of that layer,
so before writing "there's no way to do X per invocation", ask whether X is a
config key: the ask is usually already met, and the reply is a `--config-set`
recipe plus a docs fix where the docs don't connect the flag to the setting.
Pinning is all that covers — weigh the request's residual asks on their own
merits.

### Suggesting Aliases for Niche Feature Requests

Worktrunk keeps its flags and config keys few and lets users add their own
commands as aliases, so the standing answer to a narrow request is an alias the
reporter can paste into their config today. A request is narrow when it serves
one reporter's workflow or a small share of users, such as an idempotent
create-or-switch or a push after every merge.

Reading the built-in command's source tends to suggest that an alias can't do
the job, because the source shows only the path the built-in takes. An alias
runs any shell command, so it can replace one part of a built-in command with
plain `git` and keep the rest through `wt step` and `wt hook`. Write one and run
it before saying there is no way.

In user config, an `[aliases]` entry runs as `wt <name>` in every repository,
unless a built-in command already has that name.

The reporter will run the alias on branches they care about. Try it in a scratch
repository first, including where it could surprise them, such as a branch that
already exists or a dirty worktree, and say in the reply where it behaves
differently from what they asked for. For example, a create-or-switch alias
inherits `wt switch <name>`'s habit of creating a local branch from a *remote*
one of the same name.

These requests recur. Linking the earlier threads, open or closed, shows the
reporter that an alias is how the project usually answers, and the
[aliases docs](https://worktrunk.dev/extending/#aliases) and
[tips & patterns](https://worktrunk.dev/tips-patterns/) show what else one can
do.

## Weekly Maintenance: MSRV & Toolchain

Bump both MSRV and the development toolchain to **latest stable − 1**. When
Rust 1.N is the current stable release, set both to 1.(N−1).

Files to update:

| File | Field | Example (if stable is 1.94) |
|------|-------|----|
| `Cargo.toml` | `rust-version` | `"1.93"` |
| `tests/helpers/wt-perf/Cargo.toml` | `rust-version` | `"1.93"` |
| `rust-toolchain.toml` | `channel` | `"1.93.0"` |
| `.github/workflows/nightly.yaml` | `rustup override set nightly-<date>`, twice (`minimal-versions`, `check-unused-dependencies`) | a nightly from the last few weeks |

Bump the nightly pins only when the pinned date is more than three months old.
Cargo refuses a workspace whose `rust-version` exceeds the toolchain, so an
MSRV bump past a stale pin fails both jobs before they check anything.

`flake.nix` reads the channel from `rust-toolchain.toml`, so the Nix build
follows this bump. Dependabot keeps `flake.lock` current, including the
`rust-overlay` revision that has to know the new channel; a lock too old for
it fails the `nix-flake` job this PR triggers.

After bumping, run the full test suite (`cargo run -- hook pre-merge --yes`)
and verify `cargo msrv verify` passes.

## Weekly Maintenance: CI Pin Bumps

Pinned third-party versions in CI are invisible to Dependabot — it follows `Cargo.toml` deps and `uses: foo@vN` action refs, not inline `version:` strings. They drift unless this step bumps them.

Each weekly run checks every pin below against upstream and bumps whatever has drifted. A bump that can turn a whole CI leg red — an OS image, a major version, a tool whose version moves snapshots — goes on its own branch and PR, so a red matrix decides only that bump instead of holding back the week's safe ones. The weekly runner is Linux, so that PR's own checks are the only place a macOS or Windows change gets tested; open it and report what they said.

- **`baptiste0928/cargo-install@v3` blocks** in `.github/workflows/{affected,ci,coverage,nightly}.yaml` and `.github/actions/{test,tend}-setup/action.yaml` — every `version: "=X.Y.Z"` against `cargo info <crate>`. Today: `cargo-affected`, `cargo-insta`, `cargo-nextest`, `cargo-llvm-cov`, `cargo-msrv`, `cargo-udeps`, `lychee`, `worktrunk`. `cargo-affected` is pinned twice in `affected.yaml`; move both together. Verify each crate's `rust-version` against the pinned toolchain and note compatibility in the PR body (see PR #1657 for the format).
- **`hustcer/setup-nu@v3`** `version:` input — latest from `gh api repos/nushell/nushell/releases/latest --jq '.tag_name'`. Five call sites: `coverage.yaml` (`code-coverage`), `nightly.yaml` (`feature-powerset`), `benchmarks.yaml` (`benchmarks`), and `.github/actions/{test,tend}-setup/action.yaml` — `tend-setup`'s copy is what puts `nu` in the agent's sandbox, so it moves with the others.
- **Codex Cloud tools** — `.codex/cloud.sh` pins pre-commit, cargo-insta, cargo-nextest, Nushell, and PowerShell; `setup-web` pins Nushell and PowerShell. Keep cargo-insta, cargo-nextest, and Nushell level with `.github/actions/test-setup/action.yaml`, which pins the same three — the gate runs `--all-features`, so Nushell's version moves PTY snapshots. Nothing under `.github/` pins PowerShell (CI runs whatever the runner image ships), so bump that one on its own.
- **Docs site packages** in `docs/package.json` are covered by Dependabot's `/docs` npm entry. Do not duplicate those bumps in this manual pin pass. The one thing that pass does own is the `ignore` entry for `typescript` majors in `.github/dependabot.yaml`: it suppresses the proposal Dependabot would otherwise make, so nothing else can surface it. Check `npm view @astrojs/check peerDependencies.typescript` against the current `typescript` major and delete the entry once the range covers it — the rule is version-agnostic, so left in place it blocks a major `@astrojs/check` fully supports just as silently as the TypeScript 7 it was added for (#3877).
- **Runner images** — every `runs-on:` label and matrix `os:`/`runner:` value in the workflows. A pin equals what its `-latest` label currently resolves to, per the availability table in `actions/runner-images`:

  ```bash
  gh api repos/actions/runner-images/contents/README.md \
    -H 'Accept: application/vnd.github.raw' | sed -n '/^| Image/,/^$/p'
  ```

  Bump any pin the table no longer lists against `-latest`, and update `ci.yaml`'s header comment, which records the reason for each image it names. GitHub keeps two GA images per OS and begins deprecating the older one as soon as a newer goes GA, so a pin that has fallen off `-latest` is already the next one due; the table's `deprecated` badge marks that deadline, not the moment to move, and a row badged `preview` is not a bump target.

  A variant label — `-arm`, `-intel`, `-large` — has no `-latest` of its own; it follows its base image's row.

  Where a pin is deliberately held back, that comment says what the repo needs from the older image. Re-check that need against the newer image each week — upstream announces image changes as issues, so `gh search issues --repo actions/runner-images "<the need> <newer image>"` surfaces a reversal. Reading the cited issue's state is not the test — an announcement closes when its change ships, in either direction.

  The `tend-*.yaml` workflows also pin a runner, but tend's generator writes them and `uvx tend@latest init` overwrites a hand edit; file a tend issue for those.

Discovery shortcut: a recent green CI run on `main` flags cargo-install drift directly via workflow annotations. `gh run view <run-id> --json jobs --jq '.jobs[].databaseId' | xargs -I{} gh api repos/<owner>/<repo>/check-runs/{}/annotations` returns one warning per outdated pin.

## Weekly Maintenance: Statusline Cache-Check

Detect new in-process cache-miss duplicates introduced by recent changes by
profiling a real `wt list statusline --format=claude-code` trace. Asynchronous
statuslines such as Claude Code and tmux run the render repeatedly through a
session, so duplicate git subprocesses there compound into measurable
fseventsd / IPC load.

```bash
# Run from any worktree of this repo. `jq -n` builds the stdin JSON so the
# recipe is portable (the weekly job runs on ubuntu-24.04, whose GNU sed
# rejects BSD's `sed -i ''`) and so a path with a quote can't corrupt it.
jq -n --arg cwd "$PWD" '{
  hook_event_name: "Status",
  workspace: {current_dir: $cwd},
  model: {display_name: "Opus"},
  context_window: {used_percentage: 42.0}
}' > "${TMPDIR:-/tmp}/statusline-input.json"

# Debug build on purpose. `tend-weekly` installs no `wt` and restores no Rust
# cache, so `--release` means a cold optimized build of the whole dependency
# graph before the first render. The duplicate `(command, context)` pairs this
# check reads are profile-independent; only the timing columns, which this
# section doesn't triage, would be worth a release build.
cargo run -- -vv list statusline --format=claude-code \
  < "${TMPDIR:-/tmp}/statusline-input.json" > /dev/null
cargo run -- config state logs profile --format=json | jq .cache
```

The `.cache` report flags commands invoked more than once with the same context.
Triage each duplicate:

- **Legitimate** (different cwd, different ref form that can't be normalized,
  intentional double-call across phases) — note in the response and move on.
- **Cache miss** (same logical operation should hit cache but doesn't) —
  open an issue or fix it. Common shapes: `merge_base("main", "<sha>")` vs
  `merge_base("main", "branch")` keying separately;
  `worktree_at(cwd)` vs `worktree_at(porcelain_path)` not canonicalizing.

## Weekly Maintenance: LLM Model Names in Docs

Grep for current Claude and Codex pins across every tracked file:

```bash
git grep -niE "claude|codex"
```

Check the latest IDs at <https://docs.anthropic.com/en/docs/about-claude/models> and <https://developers.openai.com/codex/models>. The recommended commit-message commands should use the most recent fastest model from each vendor (Haiku for Anthropic, the smallest current Codex variant for OpenAI).

**On drift, open a PR — don't file an issue.** The source of truth is `after_long_help` in `src/cli/mod.rs`; edit it and let `cargo test --test integration test_docs_are_in_sync` regenerate the mirrors under `docs/src/content/docs/` and `skills/worktrunk/reference/`. The "smallest current variant" call is a judgment — pick the one the vendor's models page currently positions as fastest/smallest, and explain the choice in the PR body. Verifying the new model name with an installed CLI (`codex -m <name>`, etc.) isn't possible in this CI sandbox; the PR is the right output anyway, and the maintainer tests on merge.

## Weekly Maintenance: Projects Worktrunk Integrates With

Other projects change on their own schedules. Agent CLIs change the surfaces
Worktrunk's plugins hook into, and packagers and module authors carry copies of
Worktrunk that fall behind it. Each week, check both tables below.

For each change that needs action, search this repo's open issues for it, then
file one issue or add to the one already open. Link the upstream entry or the
downstream file, and say what should change and in which repository. A fix in
another repository needs the maintainer's go-ahead under **Filing issues and
PRs in other repos**, and the issue here asks for it; don't open a PR
speculatively. The home-manager module is the exception: its fix goes straight
to an upstream PR under the conditions that section sets, with no issue here.
If nothing changed, say so and move on. A source that errors or returns
nothing leaves its row unchecked, so name it rather than report no change.

### Agent CLIs

Keep Worktrunk making full use of each agent CLI. A release that adds something
Worktrunk could use, to do more or to do what it already does more simply,
needs action as much as one that breaks something Worktrunk relies on.

Read what each source published in the last week. For a GitHub repository,
list its releases with `gh release list -R <repo> -L 50` and read each new
one's notes with `gh release view`.

| App | Source to check | Integration surface |
|-----|-----------------|---------------------|
| Claude Code | `gh api repos/anthropics/claude-code/contents/CHANGELOG.md -H 'Accept: application/vnd.github.raw'`, plus `curl -sL https://code.claude.com/docs/en/statusline.md` for the statusline JSON schema | statusline stdin JSON, `WorktreeCreate`/`WorktreeRemove` hooks, plugin marketplace, `/wt-switch-create` |
| Codex | `openai/codex` | plugin marketplace |
| Antigravity | `curl -sL https://antigravity.google/docs/changelog.md` and `curl -sL https://antigravity.google/docs/hooks.md` | plugin layout (`plugins/worktrunk/.antigravity-plugin/plugin.json`, `hooks.json`), lifecycle hooks (`SessionEnd`, worktree hooks), `agy plugin install` |
| OpenCode | `anomalyco/opencode` | plugins API in `~/.config/opencode/plugins/` |
| Pi | `earendil-works/pi` | the extension events `dev/pi-extension.ts` uses, loaded from `~/.pi/agent/extensions/` |
| oh-my-pi | `can1357/oh-my-pi` | the hook events `dev/omp-hook.ts` uses, loaded from `~/.omp/agent/hooks/pre/` by its extension runner |
| Copilot CLI | `github/copilot-cli` | the hook events `dev/copilot-hooks.json` uses, installed as `hooks/worktrunk.json` under `$COPILOT_HOME` (default `~/.copilot`) |

What to flag:

- **New statusline JSON fields** — `src/commands/statusline.rs` parses `workspace.current_dir`, `model.display_name`, `context_window.used_percentage`, and `rate_limits.{five_hour,seven_day}.{used_percentage,resets_at}`. A newly added field (session cost, PR review state) may be worth surfacing in `wt list statusline`.
- **Renamed or removed hook events** — `WorktreeCreate`/`WorktreeRemove` route agent worktree creation through `wt`; a renamed event silently disables isolation rather than erroring.
- **Changed plugin install mechanisms** — `wt config plugins <app> install` breaks if the marketplace, plugins directory, or hook API changes.

### Projects that carry Worktrunk

| Project | Source to check | What it carries |
|---------|-----------------|-----------------|
| Distribution packages | Repology, below | a release |
| conda-forge | `curl -sSf https://api.anaconda.org/package/conda-forge/worktrunk` (`latest_version`); Repology doesn't list it | a release |
| home-manager | `modules/programs/worktrunk.nix` in `nix-community/home-manager` | the shell init lines, its own Claude Code hook for each event in `plugins/worktrunk/hooks/hooks.json`, the skills path inside the package |
| nixpkgs | `pkgs/by-name/wo/worktrunk/package.nix` in `NixOS/nixpkgs` | the `skills/` directories it installs by name, the shell completions command |
| aqua registry | `pkgs/max-sixty/worktrunk/registry.yaml` in `aquaproj/aqua-registry`, which `mise`'s `aqua:` backend also reads | the release asset names, and the cosign certificate identity each release's `packslip.sigstore.json` is verified against |
| mise registry | `registry/worktrunk.toml` in `jdx/mise` | the backend order (`packslip:` first, then `aqua:` and `cargo:`), the `min_version` for `packslip:`, and the workflow file (`release.yaml`) that `packslip:` requires to have signed each release on a tag |

Repology reports each distribution's version and whether it is outdated:

```bash
curl -sSf -A 'worktrunk-weekly (https://github.com/max-sixty/worktrunk)' \
  https://repology.org/api/v1/project/worktrunk |
  jq -er '.[] | "\(.repo) \(.version) \(.status)"'
```

What to flag:

- **A package behind Worktrunk's releases for longer than its usual lag.** Find
  its pending update, usually a bot's version-bump PR in the package's
  repository, and say why it stalled. Stable channels that freeze versions,
  such as NixOS stable and Manjaro stable, lag by design.
- **A copy that no longer matches Worktrunk.** Compare the downstream file with
  `main`: each hook event and the command it runs, each skill directory, each
  init line. Either side's commits can open a difference. Flag one that gives
  the copy's users different behavior from Worktrunk's own integration.
- **A downstream change that breaks this repo's packaging**, such as
  home-manager declaring an option that `homeModules.default` in `flake.nix`
  also declares.

When a project that carries Worktrunk is missing from the table, such as a new
module the feedback digest turns up, add it in a PR.

## Weekly Maintenance: Feedback Digest

Open an issue with a digest of public feedback on Worktrunk since the previous
one, following `references/feedback-digest.md`.

## README Date Check

The README blockquote opens with a month+year (e.g., "**April 2026**"). During daily
maintenance, verify the month matches the current month and update it if stale.

## Per-Workflow References

- **PR review**: `@references/review-pr.md` — Rust idioms, documentation accuracy, duplication search
- **Nightly sweep**: `@references/nightly-cleaner.md` — survey checklist, branch naming, CI-breakage ownership
