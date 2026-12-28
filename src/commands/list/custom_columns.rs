//! Pre-skeleton `wt list` template resolution and expansion (`[list.custom-columns]`
//! and `[list] url`).
//!
//! Resolved once per invocation, then expanded eagerly for every row before the
//! table skeleton renders: all template inputs (`ACTIVE_VARS`, `REPO_VARS`, plus
//! per-branch `vars.*` and `git.branch.*` from the bulk config snapshot) are
//! already in memory by then, so cells and URLs paint with the skeleton, widths
//! are measured from real content like Branch/Path, and any column that renders
//! empty for every row is dropped cleanly.
//!
//! Expansion stays off the skeleton's critical costs: one minijinja environment,
//! one parse per template per invocation, lazy resolution of referenced vars
//! via `undeclared_variables`, and zero subprocesses per cell.

use std::collections::{BTreeMap, HashMap};

use ansi_str::AnsiStr;
use minijinja::{ErrorKind, Value};
use worktrunk::config::{
    ListColumnConfig, TemplateExpandError, ValidationScope, VarScope,
    referenced_vars_for_templates, template_environment, template_render_error, validate_template,
    vars_map_to_value,
};
use worktrunk::git::Repository;
use worktrunk::path::to_posix_path;

use super::model::ListItem;
use crate::commands::command_executor::insert_repo_vars;

/// Default maximum display width for a custom column.
const DEFAULT_MAX_WIDTH: usize = 40;

/// Default drop priority — the URL band (see `COLUMN_SPECS`).
const DEFAULT_PRIORITY: u8 = 9;

/// A custom column resolved from config, ready to expand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCustomColumn {
    /// Header text (the TOML key).
    pub name: String,
    /// minijinja template; the rendered result is the cell text.
    pub template: String,
    /// Maximum display width; longer values truncate.
    pub max_width: usize,
    /// Drop order when the terminal narrows (lower = kept longer).
    pub priority: u8,
}

/// Resolve `[list.custom-columns]` config into expansion-ready columns.
///
/// Validates each definition and orders the result by (priority, name),
/// which is also the display order among custom columns. Errors abort
/// `wt list` — column config is consumed only here, so a broken template
/// can't affect other commands. (The picker degrades instead; see the
/// resolution site in `collect()`.)
pub fn resolve_custom_columns(
    columns: &BTreeMap<String, ListColumnConfig>,
    repo: &Repository,
) -> anyhow::Result<Vec<ResolvedCustomColumn>> {
    // `ColumnKind::Custom(u8)` indexes the resolved list; more entries than
    // u8 can address would silently alias columns.
    anyhow::ensure!(
        columns.len() <= usize::from(u8::MAX) + 1,
        "[list.custom-columns] supports at most 256 columns ({} configured)",
        columns.len()
    );
    let mut resolved: Vec<ResolvedCustomColumn> = columns
        .iter()
        .map(|(name, config)| {
            anyhow::ensure!(
                !name.trim().is_empty() && !name.chars().any(char::is_control),
                "Invalid [list.custom-columns] name {name:?}: must be non-empty without control characters"
            );
            anyhow::ensure!(
                config.width != Some(0),
                "Invalid [list.custom-columns.{name}] width: must be at least 1"
            );
            validate_template(
                &config.template,
                ValidationScope::List,
                repo,
                &format!("list.custom-columns.{name}"),
            )?;
            Ok(ResolvedCustomColumn {
                name: name.clone(),
                template: config.template.clone(),
                max_width: config.width.unwrap_or(DEFAULT_MAX_WIDTH),
                priority: config.priority.unwrap_or(DEFAULT_PRIORITY),
            })
        })
        .collect::<anyhow::Result<_>>()?;
    resolved.sort_by(|a, b| (a.priority, &a.name).cmp(&(b.priority, &b.name)));
    Ok(resolved)
}

/// Expand `[list.custom-columns]` and `[list] url` for every item using one
/// shared `REPO_VARS` + `ACTIVE_VARS` + `vars.*` + `git.branch.*` context.
///
/// Variables are resolved lazily from the union of `undeclared_variables(false)`
/// across the parsed templates, keeping unused fields (`worktree_path`, `vars`,
/// `git`, `upstream`, `primary_worktree_path`, …) off the skeleton path.
///
/// Only non-prunable worktree rows with a branch receive `item.url` (branches
/// without worktrees cannot run dev servers). Returns the first non-undefined
/// `list.url` render error when `url_template` was supplied and no row rendered
/// a URL, so callers can surface a single diagnostic warning.
pub fn expand_list_templates(
    columns: &[ResolvedCustomColumn],
    url_template: Option<&str>,
    items: &mut [ListItem],
    repo: &Repository,
) -> anyhow::Result<Option<TemplateExpandError>> {
    if columns.is_empty() && url_template.is_none() {
        return Ok(None);
    }

    let env = template_environment(repo);
    let names: Vec<String> = columns
        .iter()
        .map(|column| format!("list.custom-columns.{}", column.name))
        .collect();
    // Parse once per template; resolution already validated syntax, so a
    // failure here is unreachable in practice and renders empty cells.
    let templates: Vec<Option<minijinja::Template>> = columns
        .iter()
        .zip(&names)
        .map(
            |(column, name)| match env.template_from_named_str(name, &column.template) {
                Ok(template) => Some(template),
                Err(e) => {
                    tracing::debug!(name = %name, error = %e, "[{name}] parse failed after validation: {e}");
                    None
                }
            },
        )
        .collect();
    let parsed_url = url_template.and_then(|source| {
        env.template_from_named_str("list.url", source)
            .ok()
            .map(|template| (source, template))
    });

    let referenced = referenced_vars_for_templates(
        columns
            .iter()
            .map(|column| column.template.as_str())
            .chain(url_template),
    );

    // Load bulk per-branch maps only when a template references them.
    let all_vars = if referenced.contains("vars") {
        repo.all_vars_from_snapshot()?
    } else {
        HashMap::new()
    };
    let all_branch_config = if referenced.contains("git") {
        repo.all_branch_config_from_snapshot()?
    } else {
        HashMap::new()
    };
    let branch_values: HashMap<&str, Value> = all_vars
        .iter()
        .map(|(branch, entries)| (branch.as_str(), vars_map_to_value(entries)))
        .collect();
    let branch_config_values: HashMap<&str, Value> = all_branch_config
        .iter()
        .map(|(branch, entries)| (branch.as_str(), vars_map_to_value(entries)))
        .collect();
    let empty = vars_map_to_value(&BTreeMap::new());

    // Resolve repo-level `REPO_VARS` once for the whole table via the shared
    // hook/list helper, gated to variables the templates actually reference.
    let mut repo_strings = HashMap::new();
    let scope = VarScope::Referenced(&referenced);
    insert_repo_vars(&mut repo_strings, repo, scope, scope);
    let repo_context: HashMap<String, Value> = repo_strings
        .into_iter()
        .map(|(k, v)| (k, Value::from(v)))
        .collect();

    // Worktree identity is only computed when a template references it:
    // `to_posix_path` shells out to cygpath per call on Windows (Git Bash).
    let needs_worktree =
        referenced.contains("worktree_path") || referenced.contains("worktree_name");
    let needs_upstream = referenced.contains("upstream");

    let mut any_url = false;
    let mut url_error: Option<TemplateExpandError> = None;

    for item in items {
        let mut context = repo_context.clone();
        if let Some(branch) = item.branch() {
            context.insert("branch".to_string(), Value::from(branch));
        }
        if needs_worktree {
            let (worktree_path, worktree_name) = item
                .worktree_path()
                .map(|path| {
                    let display_path = to_posix_path(&path.to_string_lossy());
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    (display_path, name)
                })
                .unwrap_or_default();
            context.insert("worktree_path".to_string(), Value::from(worktree_path));
            context.insert("worktree_name".to_string(), Value::from(worktree_name));
        }
        if !worktrunk::git::is_null_oid(item.head()) {
            context.insert("commit".to_string(), Value::from(item.head()));
        }
        if !item.short_sha.is_empty() {
            context.insert(
                "short_commit".to_string(),
                Value::from(item.short_sha.as_str()),
            );
        }
        if needs_upstream
            && let Some(branch) = item.branch()
            && let Ok(Some(upstream)) = repo.branch(branch).upstream()
        {
            context.insert("upstream".to_string(), Value::from(upstream));
        }

        // Always inject vars / git.branch (empty for unknown/detached branches)
        // so `{{ vars.key | default(...) }}` works in SemiStrict mode.
        let branch_key = item.branch().unwrap_or("").to_owned();
        let vars = branch_values
            .get(branch_key.as_str())
            .unwrap_or(&empty)
            .clone();
        context.insert("vars".to_string(), vars);
        let branch_config = branch_config_values
            .get(branch_key.as_str())
            .unwrap_or(&empty)
            .clone();
        let git = Value::from_object(HashMap::from([("branch".to_string(), branch_config)]));
        context.insert("git".to_string(), git);
        let context = Value::from_object(context);

        item.custom_values = templates
            .iter()
            .zip(&names)
            .map(|(template, name)| {
                let Some(template) = template else {
                    return String::new();
                };
                match template.render(&context) {
                    Ok(value) => sanitize_cell(&value),
                    Err(e) => {
                        tracing::debug!(name = %name, branch = ?branch_key, error = %e, "[{name}] render failed for row {branch_key:?}: {e}");
                        String::new()
                    }
                }
            })
            .collect();

        if let Some((source, template)) = &parsed_url
            && item.worktree_data().is_some_and(|data| !data.is_prunable())
            && item.branch().is_some()
        {
            match template.render(&context) {
                Ok(value) => {
                    let url = sanitize_cell(&value);
                    if !url.is_empty() {
                        item.url = Some(url);
                        any_url = true;
                    }
                }
                Err(e) => {
                    tracing::debug!(branch = ?branch_key, error = %e, "[list.url] render failed for row {branch_key:?}: {e}");
                    if e.kind() != ErrorKind::UndefinedError && url_error.is_none() {
                        let available = worktrunk::config::vars_available_in(ValidationScope::List);
                        url_error = Some(template_render_error(
                            &e, &env, source, "list.url", &available,
                        ));
                    }
                }
            }
        }
    }

    Ok(if any_url { None } else { url_error })
}

/// Flatten a rendered value to one trimmed line: ANSI escape sequences are
/// removed, newlines and tabs become spaces, other control characters drop.
fn sanitize_cell(value: &str) -> String {
    value
        .ansi_strip()
        .chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use worktrunk::testing::TestRepo;

    #[test]
    fn test_sanitize_cell() {
        assert_eq!(sanitize_cell("plain"), "plain");
        assert_eq!(sanitize_cell("  padded  "), "padded");
        assert_eq!(sanitize_cell("two\nlines\there"), "two lines here");
        assert_eq!(sanitize_cell("bell\u{7}gone"), "bellgone");
        assert_eq!(sanitize_cell("\u{1b}[31mred\u{1b}[0m"), "red");
        assert_eq!(sanitize_cell("\n\n"), "");
    }

    fn column_config(template: &str) -> ListColumnConfig {
        ListColumnConfig {
            template: template.to_string(),
            width: None,
            priority: None,
        }
    }

    #[test]
    fn test_resolve_orders_by_priority_then_name() {
        let test = TestRepo::new();
        let mut columns = BTreeMap::new();
        columns.insert("B".to_string(), column_config("{{ branch }}"));
        columns.insert(
            "A".to_string(),
            ListColumnConfig {
                template: "{{ branch }}".to_string(),
                width: Some(10),
                priority: Some(12),
            },
        );
        columns.insert(
            "C".to_string(),
            ListColumnConfig {
                template: "{{ branch }}".to_string(),
                width: None,
                priority: Some(3),
            },
        );

        let resolved = resolve_custom_columns(&columns, &test.repo).unwrap();
        let names: Vec<&str> = resolved.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["C", "B", "A"]);
        assert_eq!(resolved[0].priority, 3);
        assert_eq!(resolved[1].priority, DEFAULT_PRIORITY);
        assert_eq!(resolved[1].max_width, DEFAULT_MAX_WIDTH);
        assert_eq!(resolved[2].max_width, 10);
    }

    #[test]
    fn test_resolve_rejects_invalid_definitions() {
        let test = TestRepo::new();

        let mut blank_name = BTreeMap::new();
        blank_name.insert("  ".to_string(), column_config("x"));
        let err = resolve_custom_columns(&blank_name, &test.repo).unwrap_err();
        assert!(err.to_string().contains("name"), "got: {err}");

        let mut zero_width = BTreeMap::new();
        zero_width.insert(
            "Ok".to_string(),
            ListColumnConfig {
                template: "x".to_string(),
                width: Some(0),
                priority: None,
            },
        );
        let err = resolve_custom_columns(&zero_width, &test.repo).unwrap_err();
        assert!(err.to_string().contains("width"), "got: {err}");

        let mut unknown_var = BTreeMap::new();
        unknown_var.insert("Ok".to_string(), column_config("{{ nope }}"));
        let err = resolve_custom_columns(&unknown_var, &test.repo).unwrap_err();
        assert!(err.to_string().contains("nope"), "got: {err}");

        let too_many: BTreeMap<String, ListColumnConfig> = (0..=256)
            .map(|i| (format!("C{i:03}"), column_config("x")))
            .collect();
        let err = resolve_custom_columns(&too_many, &test.repo).unwrap_err();
        assert!(err.to_string().contains("256"), "got: {err}");
    }

    #[test]
    fn test_expand_custom_columns_per_row() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&[
            "config",
            "worktrunk.state.feature.vars.ticket",
            "JIRA-9\nwrapped",
        ]);
        test.run_git(&[
            "config",
            "worktrunk.state.feature.vars.config",
            r#"{"port": 8080}"#,
        ]);
        let repo = Repository::at(test.root_path()).unwrap();
        let columns = vec![
            ResolvedCustomColumn {
                name: "Ticket".to_string(),
                template: "{{ vars.ticket }}".to_string(),
                max_width: 40,
                priority: 9,
            },
            ResolvedCustomColumn {
                name: "Port".to_string(),
                template: "{{ vars.config.port }}".to_string(),
                max_width: 40,
                priority: 9,
            },
            // A header that looks like a file extension renders raw, not
            // JSON-quoted as MiniJinja's name-based autoescape would.
            ResolvedCustomColumn {
                name: "json".to_string(),
                template: "{{ branch }}!".to_string(),
                max_width: 40,
                priority: 9,
            },
            ResolvedCustomColumn {
                name: "Repo".to_string(),
                template: "{{ repo }}".to_string(),
                max_width: 40,
                priority: 9,
            },
        ];

        let mut items = vec![
            ListItem::new_branch("abc12345".to_string(), "feature".to_string()),
            ListItem::new_branch("abc12345".to_string(), "other".to_string()),
        ];
        expand_list_templates(&columns, None, &mut items, &repo).unwrap();

        let repo_name = repo
            .repo_path()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        // Vars-backed cells are sanitized to one line; nested JSON access
        // works; identity and repo vars expand
        assert_eq!(
            items[0].custom_values,
            ["JIRA-9 wrapped", "8080", "feature!", &repo_name]
        );
        // A branch without the vars keys renders empty cells, not errors
        assert_eq!(items[1].custom_values, ["", "", "other!", &repo_name]);
    }

    #[test]
    fn test_expand_custom_columns_git_branch() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&["config", "branch.feature.jira", "PROJ-1"]);
        test.run_git(&[
            "config",
            "branch.feature.description",
            "Add telemetry\n\n# Details\nlong body",
        ]);
        let repo = Repository::at(test.root_path()).unwrap();
        let columns = vec![
            ResolvedCustomColumn {
                name: "Ticket".to_string(),
                template: "{{ git.branch.jira }}".to_string(),
                max_width: 40,
                priority: 9,
            },
            // The git-native description is multi-line; `lines | first` keeps
            // just the summary line the use case wants.
            ResolvedCustomColumn {
                name: "Summary".to_string(),
                template: "{{ git.branch.description | lines | first }}".to_string(),
                max_width: 40,
                priority: 9,
            },
        ];

        let mut items = vec![
            ListItem::new_branch("abc12345".to_string(), "feature".to_string()),
            ListItem::new_branch("abc12345".to_string(), "other".to_string()),
        ];
        expand_list_templates(&columns, None, &mut items, &repo).unwrap();

        // The branch's own git config surfaces; the multi-line description is
        // reduced to its first line.
        assert_eq!(items[0].custom_values, ["PROJ-1", "Add telemetry"]);
        // A branch without the keys renders empty cells, not errors.
        assert_eq!(items[1].custom_values, ["", ""]);
    }

    #[test]
    fn test_expand_list_url_uses_repo_vars_and_skips_branches() {
        let test = TestRepo::with_initial_commit();
        test.run_git(&[
            "config",
            "remote.origin.url",
            "https://github.com/acme/app.git",
        ]);
        test.run_git(&[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ]);
        test.run_git(&["branch", "feat/auth"]);
        test.run_git(&["update-ref", "refs/remotes/origin/feat/auth", "HEAD"]);
        test.run_git(&["config", "branch.feat/auth.remote", "origin"]);
        test.run_git(&["config", "branch.feat/auth.merge", "refs/heads/feat/auth"]);
        let repo = Repository::at(test.root_path()).unwrap();
        let repo_name = repo
            .repo_path()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut items = vec![
            ListItem::new_worktree(
                worktrunk::git::WorktreeRef::new(test.root_path(), Some("feat/auth"), "abc12345"),
                super::super::model::WorktreeData::default(),
            ),
            ListItem::new_branch("abc12345".to_string(), "branch-only".to_string()),
        ];
        let columns = vec![ResolvedCustomColumn {
            name: "Up".to_string(),
            template: "{{ upstream }}".to_string(),
            max_width: 40,
            priority: 9,
        }];

        let err = expand_list_templates(
            &columns,
            Some("http://{{ branch | sanitize }}.{{ repo }}.{{ owner }}.localhost:8080"),
            &mut items,
            &repo,
        )
        .unwrap();
        assert!(err.is_none());
        assert_eq!(
            items[0].url.as_deref(),
            Some(format!("http://feat-auth.{repo_name}.acme.localhost:8080").as_str())
        );
        assert_eq!(items[0].custom_values, ["origin/feat/auth"]);
        assert_eq!(items[1].url, None);

        // When every row fails to render a non-undefined URL error, surface it once.
        items[0].url = None;
        let err = expand_list_templates(
            &[],
            Some("http://localhost:{{ branch | int }}"),
            &mut items,
            &repo,
        )
        .unwrap()
        .expect("non-numeric branch should report render error");
        assert!(err.message.contains("list.url"), "got: {}", err.message);
    }
}
