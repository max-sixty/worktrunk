# Worktrunk Plugin for Claude Code

Git worktree management CLI integration with activity tracking.

Requires `wt` v0.81.0 or later ([worktrunk.dev](https://worktrunk.dev)).

## Features

1. **Configuration skill** — Guides LLM-powered commit message setup, project hooks (pre-start, pre-merge), and worktree path customization
2. **Activity tracking** — Shows which branches have active Claude sessions via indicators in `wt list`
3. **`/wt-switch-create` command** — Creates a worktrunk worktree and moves the current Claude session into it
4. **`/wt-diff` pane** — Lists the worktrees the session has worked in, beside the conversation, with the selected one's `wt step diff` ([docs](https://worktrunk.dev/claude-code/#wt-diff-pane-claude-code-only))

## What the hooks run

Every hook runs `wt config plugins claude hook` through `hooks/wt.sh`; that subcommand reads Claude Code's hook payload and acts on its event:

- **Activity markers**: `UserPromptSubmit`, `Notification`, `Stop`, `StopFailure` (a turn that ends on an API error), `Interrupt` (an interrupted turn), and `PreToolUse` on `AskUserQuestion` set the branch's marker; `SessionEnd` clears it.
- **Worktree creation and removal**: when Claude Code creates or removes a worktree, the `WorktreeCreate` and `WorktreeRemove` hooks run `wt switch --create` (plain `wt switch` when the branch already exists, which returns its worktree) and `wt remove` in place of Claude Code's own `git worktree` commands, so the worktree follows worktrunk's path layout and runs the project's approved worktrunk hooks.
- **`EnterWorktree` approval**: the `PermissionRequest` hook allows an `EnterWorktree` call without a dialog when its path is a worktree of the current repository at the location worktrunk's `worktree-path` template gives its branch. Every other request shows Claude Code's usual dialog and sets the branch's marker to 💬 while it waits.

## Examples

**Activity tracking across worktrees**

The 🤖 and 💬 markers appear in `wt list` output, making it easy to see which worktrees have active Claude sessions — useful when running multiple instances in parallel.

**Set up LLM commit message generation**

The configuration skill guides through configuring an AI tool (Claude Code, Codex, OpenCode, or Pi) and adding `[commit.generation]` to the user config so `wt merge` can auto-generate commit messages.

**Add pre-start hooks to run npm install automatically**

The skill configures `.config/wt.toml` with project hooks. Pre-start hooks run when creating worktrees, pre-merge hooks validate before merging.

**Start work in a fresh worktree**

`/wt-switch-create fix-auth -- Investigate the 5-minute session timeout` creates a `fix-auth` worktree in worktrunk's normal sibling layout (`<repo>.fix-auth/`), switches the session into it, and starts the task there. The branch name is optional (`/wt-switch-create -- <task>`). The worktree persists after the session — merge or remove it with `wt merge` / `wt remove` like any other.
