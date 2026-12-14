use super::{TestRepo, wt_bin, wt_command};

/// Map shell display names to actual binaries.
pub fn shell_binary(shell: &str) -> &str {
    match shell {
        "nushell" => "nu",
        "powershell" => "pwsh",
        "oil" => "osh",
        _ => shell,
    }
}

/// Execute a script in the given shell with the repo's isolated environment.
///
/// Uses a PTY so that stdout appears as a terminal to the shell. This simulates
/// real terminal behavior for shell wrapper tests (combined stdout/stderr, ANSI codes).
///
/// Supports bash, zsh and fish; callers are the unix-only `e2e_shell*` tests.
pub fn execute_shell_script(repo: &TestRepo, shell: &str, script: &str) -> String {
    use portable_pty::CommandBuilder;

    let pair = super::open_pty();

    let mut cmd = CommandBuilder::new(shell_binary(shell));

    // Isolated environment (env_clear, PATH, determinism baselines, coverage)
    super::configure_pty_command(&mut cmd);
    cmd.env("USER", "testuser");
    cmd.env("SHELL", shell_binary(shell));

    // The repo's own environment: git config, worktrunk config, and a HOME
    // under the test's temp dir rather than the developer's
    for (key, value) in repo.test_env_vars() {
        cmd.env(key, value);
    }
    // Add shell-specific no-config flags
    match shell {
        "bash" => {
            cmd.arg("--noprofile");
            cmd.arg("--norc");
        }
        "zsh" => {
            cmd.arg("--no-globalrcs");
            cmd.arg("-f");
        }
        "fish" => {
            cmd.arg("--no-config");
        }
        _ => panic!("execute_shell_script supports bash, zsh and fish, not {shell}"),
    };

    // PTY combines stdout/stderr at the terminal device level, so we don't need
    // explicit redirection. Redirecting would break the shell wrapper protocol:
    // wt_exec() captures stdout for directives, and stderr must stay separate.
    cmd.arg("-c");
    cmd.arg(script);
    cmd.cwd(repo.root_path());

    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave); // Close slave in parent

    // Read everything the "terminal" would display. Blocks until child exits &
    // PTY closes; treats Linux's EIO-on-slave-close as a clean EOF (see
    // read_pty_master_to_string).
    let mut reader = pair.master.try_clone_reader().unwrap();
    let buf = super::pty::read_pty_master_to_string(&mut reader);

    let status = child.wait().unwrap();

    if !status.success() {
        let exit_info = match status.exit_code() {
            0 => "unknown error".to_string(),
            code => format!("exit code {}", code),
        };
        panic!(
            "Shell script failed ({}):\nshell: {}\noutput: {}",
            exit_info, shell, buf
        );
    }

    // Check for shell errors in output (command not found, syntax errors, etc.)
    // These indicate problems with our shell integration code
    if buf.contains("command not found") || buf.contains("not defined") {
        panic!(
            "Shell integration error detected:\nshell: {}\noutput: {}",
            shell, buf
        );
    }

    // Normalize CRLF to LF (PTYs use CRLF on some platforms)
    buf.replace("\r\n", "\n")
}

/// Generate `wt config shell init <shell>` output for the repo.
pub fn generate_init_code(repo: &TestRepo, shell: &str) -> String {
    let mut cmd = wt_command();
    repo.configure_wt_cmd(&mut cmd);

    let output = cmd
        .args(["config", "shell", "init", shell])
        .current_dir(repo.root_path())
        .output()
        .unwrap();

    let stdout = String::from_utf8(output.stdout).unwrap();
    // Errors from evaluating the init code surface in `execute_shell_script`,
    // which runs it.
    assert!(
        output.status.success(),
        "wt config shell init {shell} failed ({}):\nstderr: {}\nstdout: {stdout}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );

    stdout
}

/// Format PATH mutation for the shells `execute_shell_script` runs.
pub fn path_export_syntax(shell: &str, bin_path: &str) -> String {
    match shell {
        "fish" => format!(r#"set -x PATH {} $PATH"#, bin_path),
        "bash" | "zsh" => format!(r#"export PATH="{}:$PATH""#, bin_path),
        _ => panic!("path_export_syntax supports bash, zsh and fish, not {shell}"),
    }
}

/// Helper that returns the `wt` binary directory for PATH injection.
pub fn wt_bin_dir() -> String {
    wt_bin().parent().unwrap().to_string_lossy().to_string()
}
