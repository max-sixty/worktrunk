# Worktrunk

Git worktree management CLI for parallel AI agent workflows, with configuration guidance and automatic activity tracking in `wt list`.

Requires `wt` v0.84.0 or later ([worktrunk.dev](https://worktrunk.dev)).

## Features

1. **Configuration skill (`/worktrunk`)** — Guides LLM commit message setup, project hooks (`pre-start`, `pre-merge`, `pre-commit`), worktree path templates, command aliases, and shell integration.
2. **Activity tracking** — Shows which worktrees have active Antigravity sessions via 🤖 (working) and 💬 (waiting/idle) indicators in `wt list`, shared across Antigravity App, Antigravity CLI, and Antigravity IDE.

## What the hooks run

Every hook runs `wt config plugins antigravity hook` through `hooks/wt.sh`, reading Antigravity's stdin payload (`cwd` and `workspacePaths`) to locate the worktree:

- **`PreInvocation`** — sets 🤖 on the worktree's branch.
- **`PreToolUse` (`ask_question`)** — sets 💬 while waiting for an answer and returns `{"decision": "allow"}`.
- **`Stop`** — sets 💬 when the turn finishes or is canceled.

Antigravity has no `SessionEnd` event, so markers stay at 💬 after a session closes until another session runs in that worktree or you run `wt config state marker clear`.

## Documentation

- Agent integration guide: [worktrunk.dev/claude-code](https://worktrunk.dev/claude-code/)
- Source & issues: [github.com/max-sixty/worktrunk](https://github.com/max-sixty/worktrunk)
