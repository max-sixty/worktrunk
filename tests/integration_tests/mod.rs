// Note: Some tests require Unix-specific features (PTY, shell integration).
// Those are gated at the individual test or file level with #[cfg(unix)],
// #[cfg_attr(windows, ignore)], or #[cfg(all(unix, feature = "shell-integration-tests"))].
//
// Windows path differences are handled by snapshot filters in setup_snapshot_settings().

pub mod antigravity_hook;
pub mod approval_pty;

pub mod approval_save;
pub mod approval_ui;
pub mod approvals;
pub mod bare_repository;
pub mod ci_status;
pub mod claude_hook;
pub mod completion;
pub mod completion_validation;
pub mod config_init;
pub mod config_show;
pub mod config_show_theme;
pub mod config_state;
pub mod config_update_pty;
pub mod configure_shell;
pub mod copilot_hook;
pub mod custom;
pub mod default_branch;
pub mod diagnostic;
pub mod directives;
pub mod doc_templates;
pub mod e2e_shell;
pub mod e2e_shell_post_start;
pub mod eval;
pub mod for_each;
pub mod foreground_jobs;
pub mod git_error_display;
pub mod help;
pub mod hook_show;
pub mod init;
pub mod list;
pub mod list_config;
pub mod list_layout;
pub mod list_progressive;
pub mod merge;
pub mod merge_source;
pub mod merge_tree_probe;
pub mod nushell_default_config_dir;
pub mod output_system_guard;
pub mod packaged_assets;
pub mod post_start_commands;
pub mod private_project_config;
pub mod push;
pub mod readme_sync;
pub mod remove;
pub mod repository;
pub mod security;
pub mod select_config;
pub mod shell_integration_prompt;
pub mod shell_integration_windows;
pub mod shell_powershell;
pub mod shell_wrapper;
pub mod snapshot_formatting_guard;
pub mod statusline;
pub mod step_alias;
pub mod step_copy_ignored;
pub mod step_diff;
pub mod step_promote;
pub mod step_prune;
pub mod step_relocate;
pub mod step_tether;
pub mod switch;
pub mod switch_picker;
pub mod switch_picker_dry_run;
pub mod user_hooks;
pub mod version_build;
