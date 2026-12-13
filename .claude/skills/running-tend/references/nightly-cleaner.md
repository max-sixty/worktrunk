# Nightly Sweep — Worktrunk Specifics

## Survey Checklist

For each `.rs` file in the survey, also check:

- **System docstring** — modules with cached state, coordination logic, or non-obvious invariants need a spec docstring (see AGENTS.md "System Docstrings"). Flag if missing or stale.

## Branch Naming

`nightly/clean-$GITHUB_RUN_ID`

## Repo-Wide CI Breakage

A failure that reproduces identically on `main` and every PR (a broken system-package install in `code-coverage`, say) is reported by `tend-ci-failures` and dispatched to triage — the watched workflows are listed under `ci-failures.watched_workflows` in `.config/tend.yaml`; a non-required job failing is enough to report it. A cancelled run does not trigger it, so record a breakage that shows up only as cancellations in the summary rather than assuming a handoff.

## Dependabot Alerts on the Docs Site

An alert whose manifest is under `docs/` concerns the static documentation site's build-time dependencies. When Dependabot can't produce an update inside the current version ranges, wait for upstream: open no override PR and no tracker issue, and treat the alert as settled rather than untracked. It closes once an upstream release accepts the patched version and Dependabot's regular updates pull it in. Report it in the summary only if it has an in-range fix that Dependabot isn't proposing. The failed Dependabot update runs for that package on `main` (`npm_and_yarn in /docs for <package>`) are the same unavailable fix, so the default-branch CI check gets the same treatment: no lockfile bump, no override PR, no tracker.
