# Worktrunk plugin

The repository root is the marketplace for Claude Code and Codex and the bulk plugins parent for Antigravity (`agy plugin install https://github.com/max-sixty/worktrunk` auto-discovers `plugins/` and skips the Codex-only `plugins/worktrunk-markers`). Claude, Codex, and Antigravity all install plugins/worktrunk; Codex also installs plugins/worktrunk-markers. Keep each manifest at the path its loader requires, and keep the repo root free of `gemini-extension.json` so Antigravity does not treat the whole repository as a Gemini CLI extension.

## Plugin layout

- Repo-local maintainer skills live in .claude/skills/; .agents/skills points there. This symlink does not work on Windows checkouts with core.symlinks=false.
- Claude discovers plugins/worktrunk/hooks/hooks.json by convention. The worktrunk Codex manifest declares an empty inline `hooks` object so Codex does not load Claude events from that same file; an absent key makes Codex read it and warn at startup. Antigravity loads plugins/worktrunk/hooks.json at the plugin root (using `.antigravity-plugin/plugin.json` as its manifest) and ignores hooks/hooks.json.
- Codex hooks live in plugins/worktrunk-markers, a hooks-only plugin. Codex binds hook approval to a fingerprint of every file in the plugin directory, so hooks beside the skills would need review after each skill or docs change. Keep that directory to its manifest and shims: any change there, including a manifest `version` bump, makes every Codex user approve the hooks again. Its hooks/wt.sh and hooks/wt.cmd are real copies of the plugins/worktrunk shims, since Codex's installer drops symlinks; test_codex_markers_shims_match keeps them identical.
- Claude hooks run `wt config plugins claude hook`, which dispatches on the payload event. Keep commands literal for Anthropic's plugin directory validator, and `$CLAUDE_PLUGIN_ROOT` unbraced for fish.
- Antigravity hooks run `bash ./hooks/wt.sh config plugins antigravity hook || echo {}` (and `|| echo '{"decision":"allow"}'` on `PreToolUse` so a missing/older `wt` never blocks `ask_question`) with the plugin root as working directory; `wt` reads the camelCase JSON payload on stdin (`hookEventName`, `cwd`, `workspacePaths`) and prints `{}` (or `{"decision":"allow"}` for `PreToolUse`). Antigravity's `hooks.json` schema has no `commandWindows` field, so bare `bash ./hooks/wt.sh` shares Claude's Windows `bash.exe` limitation.
- Claude and Antigravity call plugins/worktrunk/hooks/wt.sh; Codex calls its copy. On Windows, Codex commandWindows calls hooks/wt.cmd to find Git Bash before running wt.sh. The command must parse in cmd.exe, Windows PowerShell, and pwsh; test it in all three shells with a plugin path containing spaces. Marker failures must not raise hook errors.
- The Codex manifest uses the native PLUGIN_ROOT variable, braced as `${PLUGIN_ROOT}` in Windows commands for Codex's textual substitution. SessionEnd has a three-second timeout, Codex's event ceiling.
- The shared skills mirror exposes wt-switch-create to Codex and Antigravity, even though only Claude can switch the current session directory. Keep one authored skill tree.
- hooks/register.tsx is the plugin's one Claude Code hooks module (the early-access function hooks API), named under `modules` in hooks/hooks.json; it serves `/wt-diff`. types/index.d.ts is its state contract and tests/ its suite. Claude Code releases without modules drop the key and still load `hooks`, and Codex and Antigravity never read it. Work on it with `claude --plugin-dir plugins/worktrunk`, which overrides an installed copy, and check it with `claude plugin validate plugins/worktrunk` and `claude plugin test plugins/worktrunk`.

test_plugin_layout_is_consolidated checks loader paths and layout. test_docs_are_in_sync checks the skills mirror.

### Plugin skills are a generated mirror

Repo-root skills/ is the authored set. plugins/worktrunk/skills/ is a generated, real-file mirror; edit the root and run test_docs_are_in_sync. Codex drops symlinks while installing a plugin.

## Activity markers

Claude hooks mark working on UserPromptSubmit, waiting on Notification, AskUserQuestion, PermissionRequest, Stop, StopFailure (a turn ending on an API error, which skips Stop), and Interrupt (an interrupted turn, which skips Stop), and clear on SessionEnd. PostToolBatch marks working again once the tool calls that waited on a permission prompt or a question finish, and only for the session or subagent that asked. The marker-only events run as async hooks so Claude Code does not wait on the write; PermissionRequest stays synchronous because its output approves EnterWorktree, which Claude Code ignores from an async hook. Async writes are unordered. Each reads and writes the marker under `.git/wt/marker.lock`, and one that finds config.lock held retries for up to a second. Claude resolves markers from CLAUDE_PROJECT_DIR, which also leaves EnterWorktree sessions marked on their launch worktree.

Antigravity hooks mark working on PreInvocation, waiting on PreToolUse (`ask_question`) and Stop (including user cancellation). Antigravity has no SessionEnd event, so the marker rests at 💬 after a session closes until another session runs or `wt config state marker clear`. Antigravity resolves the worktree from the stdin payload's `cwd` (falling back through `workspacePaths` until one resolves to a Git repository), never the hook process working directory (which is the plugin root).

Codex hooks mark working on UserPromptSubmit, waiting on PermissionRequest and Stop, and clear on SessionEnd. Codex currently resolves the worktree from the hook process directory. When a harness exposes a stable session project directory, pass it with Worktrunk's global -C.
