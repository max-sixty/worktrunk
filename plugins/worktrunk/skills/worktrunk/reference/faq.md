# FAQ

## How does Worktrunk compare to alternatives?

### vs. branch switching

Branch switching uses one directory: uncommitted changes from one agent get mixed with the next agent's work, or block switching entirely. Worktrees give each agent its own directory with independent files and index.

### vs. Plain `git worktree`

Git's built-in worktree commands work but require manual lifecycle management:

```console
# Plain git worktree workflow
$ git worktree add -b feature-auth ../myproject.feature-auth main
$ cd ../myproject.feature-auth
# ...work, commit, push...
$ cd ../myproject
$ git merge feature-auth
$ git worktree remove ../myproject.feature-auth
$ git branch -d feature-auth
```

Worktrunk automates the full lifecycle:

```console
$ wt switch --create feature-auth  # Creates worktree, runs setup hooks
# ...work...
$ wt merge                            # Merges into default branch, cleans up
```

No cd back to main — `wt merge` runs from the feature worktree and merges into the target, like GitHub's merge button.

What `git worktree` doesn't provide:

- Consistent directory naming and cleanup validation
- Project-specific automation (install dependencies, start services)
- Unified status across all worktrees (commits, CI, conflicts, changes)

### vs. git-machete / git-town

Different scopes:

- **git-machete**: Branch stack management in a single directory
- **git-town**: Git workflow automation in a single directory
- **worktrunk**: Multi-worktree management with hooks and status aggregation

These tools can be used together—run git-machete or git-town inside individual worktrees.

### vs. Git TUIs (lazygit, gh-dash, etc.)

Git TUIs operate on a single repository. Worktrunk manages multiple worktrees, runs automation hooks, and aggregates status across branches. TUIs work inside each worktree directory.

## How much disk do worktrees use?

Worktrees share one `.git`. Each adds a checkout of the tracked files, plus whatever gitignored build output you copy in.

On APFS, btrfs, and XFS (not ext4 or NTFS), [`wt step copy-ignored`](https://worktrunk.dev/step/#wt-step-copy-ignored--copy-on-write) reflinks that output, so a new worktree shares the primary worktree's disk blocks. A later build rewrites only what changed, and the rest stays shared.

## Does Worktrunk support stacked branches?

Not natively — stacked-branch workflows are a large design space, so Worktrunk treats them as an extension rather than a built-in. [`worktrunk-sync`](https://github.com/pablospe/worktrunk-sync) is a community tool that auto-detects the branch dependency tree from git history and rebases each branch onto its parent in topological order. Install with `cargo install worktrunk-sync` and run as `wt sync` (via [custom subcommands](https://worktrunk.dev/extending/#custom-subcommands)).

## How do I move uncommitted changes to a new worktree?

Stash the changes, create the worktree, then pop:

```bash
git stash push -u           # -u also stashes untracked files
wt switch --create feature  # new branch off the default branch
git stash pop               # changes reappear in the new worktree
```

The stash lives in the shared `.git` directory, so it's reachable from the new worktree. The original branch is left clean.

`wt switch --create` bases the new branch on the default branch. To base it on the current commit instead, pass `--base=@` (needed when the current branch has commits beyond the default branch).

## There's an issue with my shell setup

If shell integration isn't working (auto-cd not happening, completions missing, `wt` not found as a function), work through the [shell integration](https://worktrunk.dev/shell-integration/#debugging-checklist) debugging checklist — it covers each warning `wt switch` prints and what to check for every shell.

Or hand it to an agent: install the [Worktrunk plugin](https://worktrunk.dev/claude-code/) in Claude Code and ask it to debug the Worktrunk shell integration. It runs `wt config show`, inspects the shell config files, and identifies the issue.

If neither settles it, please [open an issue](https://github.com/max-sixty/worktrunk/issues/new?title=Shell%20setup%20issue&body=%23%23%20Shell%20and%20OS%0A%0A-%20Shell%3A%20%0A-%20OS%3A%20%0A%0A%23%23%20Output%20of%20%60wt%20config%20show%60%0A%0A%60%60%60%0A%0A%60%60%60%0A%0A%23%23%20What%20Claude%20found%20%28if%20available%29%0A%0A) with the output of `wt config show`, the shell (bash/zsh/fish), and OS. (And even if it fixes the problem, feel free to open an issue: non-standard success cases are useful for ensuring Worktrunk is easy to set up for others.)

## What does `-v` / `-vv` do?

Three verbosity levels. Each is a superset of the previous one.

| Level | Stderr | Files (`.git/wt/logs/`) | Use case |
|-------|--------|-------------------------|----------|
| (none) | Warnings only | — | Normal use |
| `-v` | + Info: hook output, alias template variable resolution | — | Debugging hooks/aliases |
| `-vv` | Same as `-v` | + `trace.log`, `trace.jsonl`, `subprocess.log`, `diagnostic.md` | Filing a bug |

With `-vv`, stderr shows the log directory. See [`wt config state logs`](https://worktrunk.dev/config/#wt-config-state-logs) for the file formats.

`RUST_LOG` overrides the flag baseline when set (`RUST_LOG=debug wt -v` lifts `-v` to debug-on-stderr).

The flags only reach a command you type; shell completion runs as its own process with nowhere to pass one. Set `WORKTRUNK_VERBOSE=0|1|2` to apply the level to every `wt` command in that environment, completion included and background hooks excepted — it's the env-var equivalent of `-v`/`-vv`, so level 2 writes the same `trace.log`/`trace.jsonl`/`subprocess.log`/`diagnostic.md` files. An explicit `-v`/`-vv` on a command raises the level further but never lowers this baseline. To profile a slow tab-completion, run it the way your shell does — e.g. `WORKTRUNK_VERBOSE=2 COMPLETE=fish wt -- wt switch ''` — then render the result with `wt config state logs profile`.

## What files does Worktrunk create?

### 1. Worktree directories

Created by `wt switch <branch>` when switching to a branch that doesn't have a worktree. Use `wt switch --create <branch>` to create a new branch. Default location is `../<repo>.<branch>` (sibling to the main worktree), configurable via `worktree-path` in user config.

**To remove:** `wt remove <branch>` removes the worktree directory and deletes the branch if it's merged.

### 2. Config files

| File | Created by | Purpose |
|------|------------|---------|
| `~/.config/worktrunk/config.toml` | `wt config create` | User preferences |
| `~/.config/worktrunk/approvals.toml` | Approving project commands | Approved hook and alias commands |
| `~/.codex/worktrunk-commit-instructions.txt` | Accepting first-run Codex commit setup | Minimal Codex instructions used by the saved commit command |
| `.config/wt.toml` | `wt config create --project` | Project hooks (checked into repo) |

User config location: `$XDG_CONFIG_HOME/worktrunk/` (or `~/.config/worktrunk/`) on Linux/macOS, `%APPDATA%\worktrunk\` on Windows.

**To remove:** Delete directly. User config: `rm ~/.config/worktrunk/config.toml`. Project config: `rm .config/wt.toml` (and commit). Codex instructions: `rm ~/.codex/worktrunk-commit-instructions.txt` after changing or removing the saved Codex commit command. That command fails if the file is removed first.

### 3. Shell integration

`wt config shell install` appends a line to the bash, zsh, and PowerShell rc files, and writes worktrunk's own wrapper and completion files whole for fish and Nushell. [Shell integration](https://worktrunk.dev/shell-integration/#files-created) names the file each shell gets.

**To remove:** `wt config shell uninstall`.

### 4. Metadata in `.git/` (automatic)

Worktrunk stores repository state, caches, and logs under `.git/`:

| Location | Purpose | Created by |
|----------|---------|------------|
| `git config worktrunk.*` | Cached default branch, branch markers, custom variables | Various commands |
| `.git/wt/switch-history.json` | The worktree `wt switch -` returns to | `wt switch` |
| `.git/wt/marker.lock` | Lock file for activity markers | Agent plugins |
| `refs/wt-backup/<branch>` | [Squash backups](https://worktrunk.dev/step/#wt-step-squash--recovering-staged-changes) and backups of changes discarded by `wt remove --force`; preserved by state clearing | `wt step squash`, `wt merge`, `wt remove --force` |
| `.git/wt/cache/{kind}/*.json` | Cached CI status, the largest PR/MR number seen (sizes the `wt list` CI column), and git command results (merge-tree, integration probes, diff stats, ancestry checks, ahead/behind counts, merge bases) | `wt list`, `wt merge`, `wt remove` |
| `.git/wt/cache/summary/{branch}/{hash}.json` | Cached LLM branch summaries, content-addressed by diff hash | `wt list --full`, `wt switch` (when `[list] summary = true`) |
| `.git/wt/cache/status-explanations/shown.json` | Status explanations shown in the current footer rotation | `wt list` |
| `.git/wt/cache/picker-preview/*.json` | Rendered preview panes for the interactive picker | `wt switch` |
| `.git/wt/logs/{branch}/**/*.log`, `*.log.head` | Background hook output and the recorded starting commit for each log | Hooks, background `wt remove` |
| `.git/wt/logs/internal-*.log` | Output of repository-wide background operations, such as trash deletion | `wt remove` |
| `.git/wt/logs/commands.jsonl`, `commands.jsonl.old` | Command audit log (~2MB max), and the previous log once it rotates | Hooks, LLM commands |
| `.git/wt/logs/trace.log` | Human debug trace for issue reporting | Running with `-vv` |
| `.git/wt/logs/trace.jsonl` | Machine trace (one JSON object per record) | Running with `-vv` |
| `.git/wt/logs/subprocess.log` | Raw uncapped subprocess stdout/stderr (may be multi-MB) | Running with `-vv` |
| `.git/wt/logs/diagnostic.md` | Diagnostic report for issue reporting (leads with the performance profile) | Running with `-vv` |
| `.git/wt/trash/<name>-<timestamp>` | Staged worktree contents pending background deletion | `wt remove` |
| `.git/wt/trash.lock` | Lock for background trash deletion | `wt remove` |
| `.git/wt/staging/relocate/`, `.git/wt/staging/promote/` | Worktrees and ignored files parked while they move; removed when the command finishes. A command that fails partway can leave a live worktree or the only copy of ignored files here | `wt step relocate`, `wt step promote` |

None of this is tracked by git or pushed to remotes.

**To remove:** `wt config state clear` removes repository state: config keys, caches, markers, hints, variables, logs, and stale trash. It prompts before removing anything worktrunk can't recompute, unless you pass `--yes`.

### 5. Agent integrations

Created by the `wt config plugins <agent>` install commands. Each writes outside worktrunk's own config directory, into the agent's:

| File | Created by | Purpose |
|------|------------|---------|
| `~/.config/opencode/plugins/worktrunk.ts` | `wt config plugins opencode install` | Activity markers in `wt list`; OpenCode 2 worktrees through `wt` |
| `~/.copilot/hooks/worktrunk.json` | `wt config plugins copilot install` | Activity markers in `wt list` |
| `~/.pi/agent/extensions/worktrunk.ts` | `wt config plugins pi install` | Activity markers in `wt list` |
| `~/.omp/agent/hooks/pre/worktrunk.ts` | `wt config plugins omp install` | Activity markers in `wt list` |
| `~/.claude/settings.json` | `wt config plugins claude install-statusline` | Adds a `statusLine` entry running `wt list statusline --format=claude-code` |

The OpenCode path follows `$OPENCODE_CONFIG_DIR` > `$XDG_CONFIG_HOME/opencode` > `~/.config/opencode`; the Copilot CLI path follows `$COPILOT_HOME`; the Pi path follows `$PI_CODING_AGENT_DIR`; the oh-my-pi path follows `$PI_CONFIG_DIR`, `$OMP_PROFILE`/`$PI_PROFILE`, and `$PI_CODING_AGENT_DIR`; Claude Code's follows `$CLAUDE_CONFIG_DIR`. These four agent files are worktrunk's own, so install writes them whole (and uninstall removes them whole). `settings.json` belongs to Claude Code, so install merges the `statusLine` key into it and leaves the rest untouched.

`wt config plugins antigravity install`, `wt config plugins claude install`, and `wt config plugins codex install` write nothing themselves — they run `agy` / `claude` / `codex` to register and install the plugin, and each CLI records that in its own config (`~/.gemini/config/plugins/`, `~/.claude/plugins/`, `~/.codex/config.toml`).

**To remove:** `wt config plugins copilot uninstall`, `wt config plugins opencode uninstall`, `wt config plugins pi uninstall`, and `wt config plugins omp uninstall` delete their plugin or hooks file. `wt config plugins antigravity uninstall` / `claude uninstall` / `codex uninstall` remove the plugin (and marketplace, where applicable) through that CLI. The statusline entry is removed by editing `settings.json`.

### 6. Temporary files (automatic)

Worktrunk creates temporary Git index copies inside `$TMPDIR/worktrunk-temp-index-*` directories. `wt list`, `wt list statusline`, `wt step diff`, `wt step commit --dry-run`, `wt step squash --dry-run`, and `wt switch` use them to inspect staged or working-tree state without changing the real index; `wt remove --force` uses them to back up uncommitted changes. `wt list` also creates a `$TMPDIR/worktrunk-list-objects-*` directory so its merge probes do not add unreachable objects to the repository. Checking whether a branch has landed can create a `$TMPDIR/worktrunk-merge-*` directory for the files that Git hands to merge drivers. When the system temp directory is unavailable, all fall back to Git's metadata: `worktrunk-list-objects-*` and `worktrunk-merge-*` under the Git common directory and `worktrunk-temp-index-*` under the worktree's Git directory. A normal exit removes these directories. A process that crashes, or exits with work still running, leaves its directory behind; the next command that creates one of these directories removes it once it is an hour old and the process that made it has exited.

### What Worktrunk does NOT create

- No files outside the six sections above: `.git/`, worktrunk's config directory, worktree directories, the shell startup files and wrapper paths of section 3, the agent config paths of section 5 (only when you run a `wt config plugins` install), and the system temporary directory
- No global git hooks
- No modifications to `~/.gitconfig`
- No long-running background processes or daemons

## What can Worktrunk delete?

Worktrunk can delete **worktrees** and **branches**. Both have safeguards.

### Worktree removal

`wt remove` mirrors `git worktree remove`: it refuses to remove worktrees with uncommitted changes (staged, modified, or untracked files). The `--force` flag removes the worktree anyway, after saving those changes (except ignored files and changes inside submodules) to `refs/wt-backup/<branch>` and printing a command to recover them. It treats a detached worktree's commits the same way when they are on no branch or tag, unless they're already integrated.

Removal also refuses, `--force` included, when the directory at a registered path no longer holds the worktree registered there — a clone made there after the worktree was deleted, say, or another worktree of the same repository moved onto the path. `--force` waives uncommitted changes, not the check for what the directory holds, and `git worktree remove` refuses the same cases. Nor does `--force` remove a worktree that has the repository itself inside its directory.

Removing a worktree also deletes any worktree nested inside its directory, as `git worktree remove` does. If the nested worktree is locked, or has uncommitted changes or commits on no branch, removal refuses and names it. `--force` deletes it anyway, and the backup doesn't include its files. `wt step prune` skips a worktree that contains another.

To protect a worktree from removal entirely (say it holds a local database), lock it:

```bash
git worktree lock ../myproject.feature-auth --reason "Contains local database"
```

Locked worktrees show `⊞` in `wt list`. Neither `git worktree remove` nor any Worktrunk removal path — `wt remove` or `wt merge` — will delete them, even with `--force`. Unlock with `git worktree unlock`.

### Branch deletion

By default, `wt remove` only deletes branches whose content is already in the default branch. Branches showing `_` (same commit, clean) or `⊂` (integrated) in `wt list` are safe to delete.

For the full algorithm, see [Branch cleanup](https://worktrunk.dev/remove/#branch-cleanup) — it handles squash-merge and rebase workflows where commit history differs but file changes match.

Use `-D` to force-delete branches with unmerged changes. Use `--no-delete-branch` to keep the branch regardless of status.

A branch checked out in a second worktree is retained regardless, `-D` included. Deleting it would leave that worktree unable to resolve `HEAD`; only `git worktree add --force` produces that state.

Deleting a branch also clears its [marker](https://worktrunk.dev/config/#wt-config-state-marker) and, as `git branch -D` does, its `branch.<name>` git config, so a later branch with the same name starts without either.

### Other cleanup

- `wt merge` / `wt step push` — the target branch's checked-out worktree is updated to the merged commits, so a file those commits delete disappears from it, and an ignored file at a path they track is overwritten — the same result a `git merge` run in that worktree would produce. Uncommitted changes at paths the merge doesn't touch stay in place, staged or not; one at a path it does touch refuses the merge upfront, naming the file
- `wt remove` / `wt step prune` — unregister a stale worktree (`⊟` in `wt list`) by deleting its `.git/worktrees/<id>` entry, as `git worktree prune` does, but for that worktree only. Files still in its directory stay. An entry whose index holds staged changes, or with a rebase, merge, or other operation in progress, is kept unless `wt remove --force` names it, since `git worktree repair` can restore it only while the entry exists
- `wt remove` — also stops the removed worktree's `git fsmonitor--daemon` (under `core.fsmonitor=true`), and resumes deleting `.git/wt/trash/` entries an interrupted removal left behind
- `wt config state clear` — clears config keys, caches, markers, hints, variables, logs, and stale trash
- `wt config shell install` — replaces an existing fish or Nushell wrapper file whole, and removes one an older version installed at a previous location (fish `conf.d/wt.fish`, Nushell `<config-dir>/vendor/autoload/wt.nu`), printing each removal; [Files created](https://worktrunk.dev/shell-integration/#files-created) names the file each shell gets
- `wt config shell uninstall` — removes recognized initialization lines from bash/zsh/PowerShell rc files and fish's `config.fish`, and deletes wrapper and completion files carrying worktrunk's content markers (fish `functions/`, `conf.d/`, and `completions/`; nushell `vendor/autoload`). Customized initialization lines must be removed manually. Every removed line is printed
- `wt config plugins copilot uninstall` / `wt config plugins opencode uninstall` / `wt config plugins pi uninstall` / `wt config plugins omp uninstall` — deletes the `worktrunk.json` or `worktrunk.ts` file its install wrote, leaving the rest of the agent's config directory alone

See [What files does Worktrunk create?](#what-files-does-worktrunk-create) for details.

## What commands does Worktrunk execute?

Worktrunk runs `git` commands internally and optionally runs the forge CLI (`gh`, `glab`, `tea`, or `az`) for CI status and PR/MR lookups. Beyond that, user-defined commands execute in four contexts:

1. **User hooks** (`~/.config/worktrunk/config.toml`) — Personal automation for all repositories
2. **Project hooks** (`.config/wt.toml`) — Repository-specific automation
3. **LLM commands** (`~/.config/worktrunk/config.toml`) — Commit message generation and [branch summaries](https://worktrunk.dev/llm-commits/#branch-summaries)
4. **--execute flag** — Explicitly provided commands

User hooks and user aliases don't require approval (you defined them). Commands from project hooks and project aliases require approval on first run. Approved commands are saved to the approvals file (`approvals.toml`). If a command changes, Worktrunk requires new approval.

### Example approval prompt

```console
▲ repo needs approval to execute 3 commands:

○ pre-start install:
  npm ci
○ pre-start build:
  cargo build --release
○ pre-start env:
  echo 'PORT={{ branch | hash_port }}' > .env.local

❯ Allow and remember? [y/N]
```

Use `--yes` to bypass prompts (useful for CI/automation).

### Command log

All hook executions and LLM commands are recorded in `.git/wt/logs/commands.jsonl`, one JSON object per line; [`wt config state logs`](https://worktrunk.dev/config/#wt-config-state-logs) lists the fields.

View the log with `wt config state logs get`, or query directly:

```console
# Recent commands
$ tail -5 .git/wt/logs/commands.jsonl | jq .

# Failed commands
$ jq 'select(.exit != 0 and .exit != null)' .git/wt/logs/commands.jsonl
```

Clear with `wt config state logs clear`.

## What exit statuses does Worktrunk use?

A script can tell why `wt` failed from its exit status:

| Status | Meaning |
|---|---|
| 0 | Success |
| 1 | Any other failure |
| 2 | Invalid input: an argument or the repository's state doesn't allow the request, such as an unknown flag, a branch that already exists, uncommitted changes, or a rebase that stops on conflicts |
| 3 | Approval required: project commands need approval and there's no terminal to ask at |
| 4 | A hook, a `wt step for-each` command, or the commit-message LLM command failed or couldn't start |
| 5 | Git or another tool Worktrunk runs, such as `gh`, failed |
| 6 | The path `wt switch` would create a worktree at holds another worktree |
| 128 + N | Cancelled by signal N: 130 for Ctrl-C, 143 for SIGTERM |

For an alias, a custom subcommand, an `--execute` program, the program `wt step tether` runs, and the `git diff` that `wt step diff` runs, `wt` exits with that program's own status. A failed hook's own status appears in the error message. When several targets of `wt remove` or `wt step for-each` fail, `wt` exits with the status they share, or 1 if they differ.

A failure that exits 1 may get one of the specific statuses in a later release; the others keep their meaning.

## Does Worktrunk work on Windows?

Yes. Core commands, shell integration, and tab completion work in both Git Bash and PowerShell. See [installation](https://worktrunk.dev/#install) for setup details, including avoiding the Windows Terminal `wt` conflict.

**Git for Windows required** — Hooks use bash syntax and execute via Git Bash, so [Git for Windows](https://gitforwindows.org/) must be installed even when PowerShell is the interactive shell.

The `wt switch` interactive picker runs on Windows too.

## How does Worktrunk determine the default branch?

Worktrunk checks the local git cache first, queries the remote if needed, and falls back to local inference when no remote exists.

If the remote's default branch has changed (e.g., renamed from master to main), clear the cache with `wt config state default-branch clear`.

For full details on the detection mechanism, see `wt config state default-branch --help`.

## My `for-each` or `--execute` alias prints the same value in every worktree

The alias body rendered once at dispatch, baking the variable to the invoking worktree's value before the nested `wt` command iterated. See [nesting templates](https://worktrunk.dev/extending/#nesting-templates) for how to pass the template through unrendered.

## What system dependencies are required?

Worktrunk requires Git 2.43 or newer.

Installing with Cargo and the default features also requires a C99 compiler for bash syntax highlighting. If tree-sitter or C compilation fails (C99 mode, `le16toh` undefined), install without syntax highlighting:

```bash
cargo install worktrunk --no-default-features --features cli
```

This disables bash syntax highlighting in command output but keeps all core functionality.

## How can I contribute?

See [Contributing](https://github.com/max-sixty/worktrunk#contributing) in the README — feedback, share links, and how to run the test suite.
