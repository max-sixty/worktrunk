---
title: "wt list"
description: "List worktrees and their status."
sidebar:
  order: 11
---
<!-- ⚠️ AUTO-GENERATED from `wt list --help-page` — edit src/cli/ to update -->

List worktrees and their status.

Shows uncommitted changes, divergence from the default branch and remote, and optional CI status and LLM summaries.

<figure class="demo">
<picture>
  <source srcset="/assets/docs/dark/wt-list.gif" media="(prefers-color-scheme: dark)">
  <img src="/assets/docs/light/wt-list.gif" alt="wt list demo" width="1600" height="900">
</picture>
<figcaption>Progressive rendering, then --full and --branches</figcaption>
</figure>

## Full mode

`--full` adds the [CI status](#ci-status) column, fetched from the forge over the network, and [LLM-generated summaries](#llm-summaries) of each branch's changes.

`--minimal` goes the other way, for a fast listing in repos with many worktrees: it shows only each worktree's branch, path, commit, and custom columns, skipping status, diffs, divergence, URLs, CI, and summaries.

## Examples

List all worktrees:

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

For worktrees branched from `topic`, `wt list --base topic` treats the local tip of `topic` as the default branch for this listing, including in JSON. It leaves the repository's default branch unchanged.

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
| *(custom)* | User-defined [custom columns](#custom-columns) from `[list.custom-columns]` user config <span class="badge-experimental"></span> |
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
| <span style='color:#0a0'>#</span> green | All checks passed |
| <span style='color:#00a'>#</span> blue | Checks in progress |
| <span style='color:#a00'>#</span> red | One or more checks failed |
| <span style='color:#a60'>#</span> yellow | Merge conflicts with the target branch |
| <span style='color:#888'>#</span> gray | No PR/MR, or no checks configured |
| <span style='color:#a60'>⚠</span> yellow | CI status could not be fetched (expired login, rate limit, network, etc.) |
| <span style='color:#a0a'>#</span> magenta | A reviewer requested changes |
| <span style='color:#0aa'>#</span> cyan | A review is required (e.g. branch protection) but not yet given |
| (blank) | Branch never pushed, forge CLI not logged in to the host, or no PR/MR and no branch workflow |

A draft PR/MR only dims the cell, and an approved one leaves the color unchanged.

Changes requested (magenta) outranks running checks, while a required review (cyan) only recolors an otherwise green or gray branch. GitLab reports only required reviews and drafts.

CI cells are clickable links to the PR or pipeline page, and appear dimmed for a draft PR/MR or when unpushed local changes make the status stale. Results are cached for 30-60 seconds; use `wt config state cache` to view or clear.

### LLM summaries

Reuses the [`commit.generation`](/config/#commit) command — the same LLM that generates commit messages. Enable with `summary = true` in `[list]` config; requires `--full`. Results are cached until the branch's diff changes.

### Custom columns

<span class="badge-experimental"></span>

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
| `sha` | string | Full commit SHA (40 chars) |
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
| `"patch_id_match"` | The branch's squashed diff matches a single commit on the default branch (e.g. a GitHub/GitLab squash merge) |

### review states

`pr.review` is one of `"changes_requested"`, `"pending"`, `"draft"`, `"approved"`, absent when the forge reports no review signal. [CI status](#ci-status) shows how each renders. The vocabulary matches Claude Code's statusline `pr.review_state` field.

`[list] json-schema = 1` selects the retired schema-1 format, a bare array of rows; https://github.com/max-sixty/worktrunk/blob/v0.83.0/docs/src/content/docs/list.md#schema-1 maps its fields to schema 2.

Missing a field that would be generally useful? [Open an issue](https://github.com/max-sixty/worktrunk/issues).

## See also

- [`wt switch`](/switch/) — Switch worktrees or open interactive picker

## Command reference

```text wt-command-reference
wt list - List worktrees and their status

Usage: wt list [OPTIONS]
       wt list <COMMAND>

Commands:
  statusline  Single-line status for the current worktree

Options:
      --format <FORMAT>
          Output format

          [default: table]
          [possible values: table, json]

      --branches
          Include branches without worktrees

      --remotes
          Include remote branches

      --base <BRANCH>
          Compare against a local branch for this listing only

      --full
          Show CI status and LLM summaries

      --minimal
          Skip per-worktree status, diffs, and CI

          Leaves each worktree's branch, path, commit, and custom columns, and skips the work behind
          status, diffs, divergence, the dev-server URL, and the CI status and summaries that [list]
          full would add. That work takes most of the listing's time in repos with many worktrees.
          JSON omits the skipped fields, and schema 2 reports collected.minimal.

      --progressive
          Show fast info immediately, update with slow info

          Displays local data (branches, paths, status) first, then updates with remote data (CI,
          upstream) as it arrives. Use --no-progressive to force buffered rendering. Auto-enabled
          for TTY.

  -h, --help
          Print help (see a summary with '-h')

Global Options:
  -C <path>
          Working directory for this command

      --config <path>
          User config file path

      --config-set <toml>
          Override config with inline TOML, e.g. --config-set list.full=true (repeatable)

  -v, --verbose...
          Verbose output (-v: template variables; -vv: debug logs)

  -y, --yes
          Skip approval prompts
```

# Subcommands

## wt list statusline

Single-line status for the current worktree.

The line carries the same cells as the worktree's row in `wt list`. A stale CI status cache makes it reach the network for a second or two, so it fits a statusline the host renders in the background — Claude Code's, a `tmux` status bar — better than a prompt the shell blocks on. Want it fast enough for a synchronous prompt? [Open an issue](https://github.com/max-sixty/worktrunk/issues).

### Output formats

- `table` (default): `branch  status  @±  ^↕  ^…±  Remote⇅  CI  URL`
- `json`: the [`wt list --format=json`](/list/#json-output) output for this one item
- `claude-code`: the `table` cells, preceded by `dir` and followed by `model  context  pace`

A cell with nothing to show is left out, so most lines are shorter than that. A line that overruns the terminal drops whole cells, least important first.

The CI reference links to its PR/MR, and a dev server URL carrying a port shows as `:3000` linking to the URL in full, dim until something answers on that port. Both are underlined terminal links.

### Claude Code mode

`--format=claude-code` reads JSON context from stdin (`.workspace.current_dir` is required; the rest are optional):

- `.workspace.current_dir` — working directory
- `.model.display_name` — model name
- `.context_window.used_percentage` — context usage (0–100), rendered as `🌔 65%`, the moon waning 🌕→🌑 as context fills
- `.rate_limits.{five_hour,seven_day}.used_percentage` — rate-limit window usage (0–100)
- `.rate_limits.{five_hour,seven_day}.resets_at` — window reset time (Unix epoch seconds)

The pace segment appears only when usage is likely to hit a rate limit before its window resets, and shows the higher-risk window: `2.9×(Tue–Tue 5pm)` reads as 2.9× the pace that would exactly fill that window. Above 90% used it shows usage instead of pace — `93%(Tue–Tue 5pm)`. Its color deepens from dim to yellow as more of the window would be spent capped.

[Claude Code statusline setup](/claude-code/#statusline-claude-code-only) has the `~/.claude/settings.json` entry that feeds this mode.

### Command reference

```text wt-command-reference
wt list statusline - Single-line status for the current worktree

Usage: wt list statusline [OPTIONS]

Options:
      --format <FORMAT>
          Output format

          Possible values:
          - table
          - json
          - claude-code: Claude Code statusline mode (reads context from stdin)

          [default: table]

  -h, --help
          Print help (see a summary with '-h')
```

<!-- END AUTO-GENERATED -->
