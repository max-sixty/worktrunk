# PR Review — Worktrunk Specifics

## Data-Loss Surface: Hold for Human Review

Worktrunk's worst failure is silently destroying a user's work. A change that
could cause that is not an agent's to merge: a force-flag bypass can read as
harmless and still discard committed work.

Hold a PR when its diff could make worktrunk destroy something it used to keep:
it adds a deletion, widens what an existing one can delete, or loosens a check
that gates one, such as the dirty-worktree check or the integration check that
lets `wt remove` delete a branch. Deletions include:

- `wt remove`, especially `-D` / `--force-delete` or `-f` / `--force`
- `git branch -D` / `-d`, `git worktree remove --force`
- `git reset --hard`, `git checkout -f`, `git clean` with `-f` / `-d` / `-x`
- `rm -rf`, `std::fs::remove_dir_all`, `std::fs::remove_file`
- shipped automation that runs the above: `plugins/*/hooks/hooks.json`,
  `plugins/*/hooks.json`, `plugins/*/.codex-plugin/plugin.json` (inline hooks),
  `plugins/*/hooks/wt.sh`, `plugins/*/hooks/wt.cmd`, and skill or alias examples users copy

The hold is for what a user can't get back: a worktree, a repository, a branch,
uncommitted work, or a file worktrunk writes on their behalf (its own config and
state, an rc file, another tool's settings). A deletion reaches none of that when
everything under its target can be regenerated, or when it is confined to a
throwaway CI or development environment. The test is the contents rather than the
directory's age: `wt step promote` creates its staging directory and removes it
inside one operation, and in between the directory holds the user's only copy of
both worktrees' ignored files.

On a match:

1. Name the deletion in the review, and how the diff could make it destroy more.
2. Request review from @max-sixty.
3. Do not approve or authorize the merge, even if it looks acceptable.

## Review Criteria

**Idiomatic Rust and project conventions:**

- Does the code follow Rust idioms? (Iterator chains over manual loops, `?` over
  match-on-error, proper use of Option/Result, etc.)
- Are there unnecessary allocations, clones, or owned types where borrows would
  suffice?
- Does new code use `.expect()` or `.unwrap()` in functions returning `Result`?
  These should use `?` or `bail!` instead.

**Testing:**

- Do the tests follow the project's testing conventions (see tests/AGENTS.md)?

**AGENTS.md compliance:**

- Review the AGENTS.md sections relevant to the changed code and flag
  deviations — code quality, error handling, command execution, data safety,
  system docstrings, etc.

**Documentation accuracy:**

When a PR changes behavior, check that related documentation still matches:

- Does `after_long_help` in `src/cli/mod.rs` and `src/cli/config.rs` still
  describe what the code does? (These are the primary sources for doc pages.)
- Do inline TOML comments in config examples match the actual behavior?
- If a new feature was added, does the relevant help text mention it?

**Documentation cruft:**

LLM-generated PRs tend to add doc sentences that teach a reader nothing: a note
that the edge case a fix covers now works, or a restatement of what the
surrounding text already implies. For each added doc sentence, ask what a reader
learns that they wouldn't already assume, and how many readers need it. When the
answer is nothing, ask for its removal in the review rather than approving past
it.

Placement follows the same audience test. A capability few readers need goes in
its own section late on the relevant page, not in the overview or setup material
every reader passes through; name a better spot rather than approving past it.

**New surfaces list current names only:**

A newly published surface that enumerates config keys, commands, or flags (a
JSON schema, completions, a docs table) lists only the current names. Deprecated
aliases stay accepted by the loader, but are not advertised anew.

**The canonical approach:**

- Special-casing one error, variant, or input where the underlying problem is
  general suggests the fix sits at the wrong layer. Ask whether it should be
  handled generally.
- Before accepting new machinery, find how the codebase already solves the same
  problem, and ask the author to reuse that rather than add a second copy.

When one of these holds, submit `COMMENT` naming it rather than `APPROVE`.

**Findings that hold the change:**

Each of these holds the change: submit `COMMENT` rather than `APPROVE`, even
when the case looks rare or the diff is otherwise correct.

- **Cost on every run of a common command.** `wt list statusline` renders on
  every prompt, and `wt list`, `wt switch`, `wt remove`, and `wt merge` run all
  day. The finding: a new subprocess or uncached repository scan (a `git` fork,
  `git submodule foreach`, `list_worktrees()`, a directory walk) that every
  run of one of these pays, rather than only runs where the state it handles
  exists. Name the call, which runs pay it, and the gate that would confine
  it. Before accepting that a path stays cheap, read the condition that guards
  the new call.
- **A broken AGENTS.md contract.** The gap between a safety check and the
  operation it gates, a missing `check_cancelled()` before falling back on a
  captured child's failure, a bypassed canonical error path, or an error that
  is dropped or swallowed instead of propagated with context.
- **A state nobody reaches.** When the fix covers a state found by testing
  rather than by a user report, find the sequence of ordinary Git or Worktrunk
  commands that produces it. A command interrupted partway through, or two
  commands racing on the same repository, counts as such a sequence. If none
  exists, the new guard, public error variant, or doc prose costs more than the
  case is worth.

**Duplication search patterns (Rust-specific):**

```bash
# For a new function, search for existing implementations
rg "fn detect.*provider|fn get.*platform|fn .*_provider" --type rust
# For code that iterates remotes and parses URLs
rg "all_remote_urls|remote_url|GitRemoteUrl::parse" --type rust
```

## Flake Tracking

When reporting flakes, use `worktrunk-bot` as the bot login for comment
deduplication:

```bash
LAST_COMMENT=$(gh issue view <issue-number> --json comments \
  --jq '[.comments[] | select(.author.login == "worktrunk-bot")] | last | {id: .url, createdAt: .createdAt}')
```
