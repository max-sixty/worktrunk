//! PowerShell shell integration tests.
//!
//! These tests verify that PowerShell shell integration works correctly.
//! Requires pwsh (PowerShell Core), which is pre-installed on GitHub Actions runners.

#![cfg(feature = "shell-integration-tests")]

use worktrunk::shell::{Shell, ShellInit};

/// Test that the PowerShell config_line() actually works when evaluated.
///
/// This is a regression test for issue #885 where `Invoke-Expression` failed
/// because command output is an array of strings, not a single string.
/// The fix was adding `| Out-String` to the config_line.
#[test]
fn test_powershell_config_line_evaluates_correctly() {
    let wt_bin = crate::common::wt_bin();
    let bin_dir = wt_bin.parent().expect("Failed to get binary directory");

    // Build a script that:
    // 1. Adds the binary directory to PATH so Get-Command wt works
    // 2. Sets WORKTRUNK_BIN so the init script can find the binary
    // 3. Runs the config_line (which uses Invoke-Expression)
    // 4. Checks if the function is defined
    let config_line = Shell::PowerShell.config_line("wt");
    let script = format!(
        r#"
$env:PATH = '{}' + [IO.Path]::PathSeparator + $env:PATH
$env:WORKTRUNK_BIN = '{}'
{}
$cmd = Get-Command wt -ErrorAction SilentlyContinue
if ($cmd -and $cmd.CommandType -eq 'Function') {{
    Write-Output 'FUNCTION_DEFINED'
}} else {{
    Write-Output "FUNCTION_NOT_DEFINED: CommandType=$($cmd.CommandType)"
}}
"#,
        bin_dir.display().to_string().replace('\'', "''"),
        wt_bin.display().to_string().replace('\'', "''"),
        config_line
    );

    let output = crate::common::command_with_wt_env("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .expect("Failed to run pwsh");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "pwsh command failed.\nstdout: {}\nstderr: {}",
        stdout,
        stderr
    );

    assert!(
        stdout.contains("FUNCTION_DEFINED"),
        "PowerShell config_line failed to define function.\n\
         Config line: {}\n\
         stdout: {}\n\
         stderr: {}",
        config_line,
        stdout,
        stderr
    );
}

/// Regression test: PowerShell wrapper must not consume short flags like -D.
///
/// When the wrapper function uses `[Parameter(ValueFromRemainingArguments)]`, PowerShell
/// promotes it to an "advanced function" which adds common parameters (-Debug, -Verbose,
/// etc.). The `-D` flag is then consumed as `-Debug` instead of being passed to the binary.
/// The fix uses `$args` (simple function automatic variable) for transparent passthrough.
#[test]
fn test_powershell_wrapper_passes_short_flags_through() {
    // Create a .ps1 mock that prints each argument on its own line.
    // Using .ps1 (not a shell script) so this works on Windows too.
    let temp_dir = worktrunk::testing::tempdir().unwrap();
    let mock_bin = temp_dir.path().join("mock-wt.ps1");
    std::fs::write(&mock_bin, "foreach ($a in $args) { Write-Output $a }\n").unwrap();

    let init = ShellInit::with_prefix(Shell::PowerShell, "wt".to_string());
    let wrapper = init.generate().unwrap();

    let mock_bin_escaped = mock_bin.display().to_string().replace('\'', "''");
    let script = format!(
        r#"
$env:WORKTRUNK_BIN = '{mock_bin_escaped}'
{wrapper}
wt remove -D test --force
"#
    );

    let output = crate::common::command_with_wt_env("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .expect("Failed to run pwsh");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "pwsh command failed.\nstdout: {stdout}\nstderr: {stderr}",
    );

    // Each argument should appear as a separate line in the mock's output.
    // If -D were consumed as -Debug (advanced function), it would be missing.
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim()).collect();
    for expected in ["remove", "-D", "test", "--force"] {
        assert!(
            lines.contains(&expected),
            "Expected argument {expected:?} to be passed through to binary.\n\
             Got lines: {lines:?}\nstdout: {stdout}\nstderr: {stderr}",
        );
    }
}

/// Regression test: the wrapper must not emit a stray exit-code line to stdout.
///
/// The wrapper used to end with `return $exitCode`. In a PowerShell function,
/// `return <value>` writes the value to the output (success) stream, so after
/// the real `wt` output the function appended a bare exit-code line (e.g. `0`).
/// That corrupts any capture of a command's output, e.g. `$out = wt list
/// --format json`. Exit-code propagation is handled by `$global:LASTEXITCODE`
/// (the `Write-Error` only surfaces a visible error record — it does not set
/// the caller's `$?` from a simple function), so the `return` was pure stdout
/// pollution.
///
/// The mock must exit with a real code so `$LASTEXITCODE` is set — a `.ps1`
/// that only calls `Write-Output` leaves `$LASTEXITCODE` unset, and the old
/// `return $null` emitted nothing, hiding the bug.
#[test]
fn test_powershell_wrapper_no_stray_exit_code_on_stdout() {
    let temp_dir = worktrunk::testing::tempdir().unwrap();
    let mock_bin = temp_dir.path().join("mock-wt.ps1");
    // Emit a single distinctive line, then exit 0 like a real native binary.
    std::fs::write(&mock_bin, "Write-Output 'MOCK_OUTPUT_LINE'\nexit 0\n").unwrap();

    let init = ShellInit::with_prefix(Shell::PowerShell, "wt".to_string());
    let wrapper = init.generate().unwrap();

    let mock_bin_escaped = mock_bin.display().to_string().replace('\'', "''");
    let script = format!(
        r#"
$env:WORKTRUNK_BIN = '{mock_bin_escaped}'
{wrapper}
wt list
"#
    );

    let output = crate::common::command_with_wt_env("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .expect("Failed to run pwsh");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "pwsh command failed.\nstdout: {stdout}\nstderr: {stderr}",
    );

    // The mock's line is the only thing that should reach stdout. Before the
    // fix, a stray `0` (the exit code) followed it.
    let lines: Vec<&str> = stdout
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(
        lines,
        vec!["MOCK_OUTPUT_LINE"],
        "wrapper leaked extra stdout (likely a stray exit-code line from `return`).\n\
         stdout: {stdout}\nstderr: {stderr}",
    );
}

/// A temp directory containing brackets must not turn directive-file operations
/// into wildcard lookups, which silently skips the directory change and cleanup.
#[test]
fn test_powershell_wrapper_handles_literal_temp_paths() {
    let temp_dir = worktrunk::testing::test_tempdir();
    let temp_path = temp_dir.path().join("temp[1]");
    let target_path = temp_dir.path().join("target");
    std::fs::create_dir(&temp_path).unwrap();
    std::fs::create_dir(&target_path).unwrap();
    let target_path = dunce::canonicalize(target_path).unwrap();

    let mock_bin = temp_dir.path().join("mock-wt.ps1");
    std::fs::write(
        &mock_bin,
        r#"
if ($env:COMPLETE) { exit 0 }
[IO.File]::WriteAllText($env:WORKTRUNK_DIRECTIVE_CD_FILE, $env:WORKTRUNK_TEST_TARGET)
exit 0
"#,
    )
    .unwrap();

    let wrapper = ShellInit::with_prefix(Shell::PowerShell, "wt".to_string())
        .generate()
        .unwrap();
    let mock_bin_escaped = mock_bin.display().to_string().replace('\'', "''");
    let script = format!(
        r#"
$ErrorActionPreference = 'Stop'
$env:WORKTRUNK_BIN = '{mock_bin_escaped}'
{wrapper}
wt switch feature
Write-Output (Get-Location).Path
exit $LASTEXITCODE
"#
    );

    let output = crate::common::command_with_wt_env("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .env("TMP", &temp_path)
        .env("TEMP", &temp_path)
        .env("TMPDIR", &temp_path)
        .env("WORKTRUNK_TEST_TARGET", &target_path)
        .output()
        .expect("Failed to run pwsh");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "pwsh command failed.\nstdout: {stdout}\nstderr: {stderr}",
    );
    assert_eq!(stdout.trim(), target_path.to_str().unwrap());
    assert_eq!(std::fs::read_dir(&temp_path).unwrap().count(), 0);
}

/// A cd file that can't be created stops the wrapper before it runs `wt`, as
/// the bash, zsh and fish wrappers stop on a failed `mktemp`.
#[test]
fn test_powershell_wrapper_stops_when_temp_file_fails() {
    let temp_dir = worktrunk::testing::test_tempdir();
    // A temp directory beneath a regular file, which nothing can create. A
    // merely missing directory isn't enough: on Windows the PowerShell process
    // creates it before the wrapper runs, so GetTempFileName succeeds there.
    let blocker = temp_dir.path().join("not-a-directory");
    std::fs::write(&blocker, "").unwrap();
    let missing_temp = blocker.join("temp");
    let marker = temp_dir.path().join("wt-ran");

    let mock_bin = temp_dir.path().join("mock-wt.ps1");
    std::fs::write(
        &mock_bin,
        r#"
if ($env:COMPLETE) { exit 0 }
[IO.File]::WriteAllText($env:WORKTRUNK_TEST_MARKER, "cd file: $env:WORKTRUNK_DIRECTIVE_CD_FILE")
exit 0
"#,
    )
    .unwrap();

    let wrapper = ShellInit::with_prefix(Shell::PowerShell, "wt".to_string())
        .generate()
        .unwrap();
    let mock_bin_escaped = mock_bin.display().to_string().replace('\'', "''");
    let script = format!(
        r#"
$env:WORKTRUNK_BIN = '{mock_bin_escaped}'
{wrapper}
wt switch feature
Write-Output "code=$LASTEXITCODE"
"#
    );

    // The wrapper also loads in Windows PowerShell, whose .NET Framework
    // creates temp files through a different API.
    let mut shells = vec!["pwsh"];
    if cfg!(windows) {
        shells.push("powershell");
    }
    let mut failures = Vec::new();
    for shell in shells {
        let _ = std::fs::remove_file(&marker);
        let output = crate::common::command_with_wt_env(shell)
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .env("TMP", &missing_temp)
            .env("TEMP", &missing_temp)
            .env("TMPDIR", &missing_temp)
            .env("WORKTRUNK_TEST_MARKER", &marker)
            .output()
            .unwrap_or_else(|e| panic!("Failed to run {shell}: {e}"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let ran = std::fs::read_to_string(&marker).ok();
        if ran.is_some() || !stdout.contains("code=1") {
            failures.push(format!(
                "{shell}: wt ran without a cd file or $LASTEXITCODE wasn't 1.\nmarker: {ran:?}\nstdout: {stdout}\nstderr: {stderr}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// A directive naming a directory that no longer exists leaves the shell where
/// it was, so the wrapper reports failure even though `wt` itself exited 0, as
/// the bash, zsh and fish wrappers do.
#[test]
fn test_powershell_wrapper_reports_failed_cd() {
    let temp_dir = worktrunk::testing::test_tempdir();
    let missing = temp_dir.path().join("removed-worktree");

    let mock_bin = temp_dir.path().join("mock-wt.ps1");
    std::fs::write(
        &mock_bin,
        r#"
if ($env:COMPLETE) { exit 0 }
[IO.File]::WriteAllText($env:WORKTRUNK_DIRECTIVE_CD_FILE, $env:WORKTRUNK_TEST_TARGET)
exit 0
"#,
    )
    .unwrap();

    let wrapper = ShellInit::with_prefix(Shell::PowerShell, "wt".to_string())
        .generate()
        .unwrap();
    let mock_bin_escaped = mock_bin.display().to_string().replace('\'', "''");
    let script = format!(
        r#"
$env:WORKTRUNK_BIN = '{mock_bin_escaped}'
{wrapper}
$before = (Get-Location).Path
wt switch feature
$code = $LASTEXITCODE
Write-Output "code=$code"
Write-Output "moved=$((Get-Location).Path -ne $before)"
"#
    );

    let output = crate::common::command_with_wt_env("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .env("WORKTRUNK_TEST_TARGET", &missing)
        .output()
        .expect("Failed to run pwsh");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("code=1"),
        "a failed cd must set $LASTEXITCODE to 1.\nstdout: {stdout}\nstderr: {stderr}",
    );
    assert!(
        stdout.contains("moved=False"),
        "the shell must stay put.\nstdout: {stdout}\nstderr: {stderr}",
    );
}

/// With `$PSNativeCommandUseErrorActionPreference` and `Stop`, a failing `wt`
/// throws out of the wrapper. The wrapper still follows the cd directive and
/// removes its cd file, as it does when the failure doesn't throw, and the
/// caller still sees the error and `$LASTEXITCODE`.
#[test]
fn test_powershell_wrapper_cleans_up_when_native_failure_throws() {
    let temp_dir = worktrunk::testing::test_tempdir();
    let cd_temp = temp_dir.path().join("temp");
    std::fs::create_dir(&cd_temp).unwrap();
    let target = temp_dir.path().join("target");
    std::fs::create_dir(&target).unwrap();
    let target = dunce::canonicalize(&target).unwrap();

    // `$PSNativeCommandUseErrorActionPreference` covers native commands only,
    // so the mock is a native executable rather than a `.ps1`.
    #[cfg(unix)]
    let mock_bin = {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_dir.path().join("mock-wt");
        std::fs::write(
            &path,
            "#!/bin/sh\n[ -n \"$COMPLETE\" ] && exit 0\nprintf '%s' \"$WORKTRUNK_TEST_TARGET\" > \"$WORKTRUNK_DIRECTIVE_CD_FILE\"\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    #[cfg(windows)]
    let mock_bin = {
        let path = temp_dir.path().join("mock-wt.cmd");
        std::fs::write(
            &path,
            "@echo off\r\nif defined COMPLETE exit /b 0\r\n<nul set /p=\"%WORKTRUNK_TEST_TARGET%\">\"%WORKTRUNK_DIRECTIVE_CD_FILE%\"\r\nexit /b 3\r\n",
        )
        .unwrap();
        path
    };

    let wrapper = ShellInit::with_prefix(Shell::PowerShell, "wt".to_string())
        .generate()
        .unwrap();
    let mock_bin_escaped = mock_bin.display().to_string().replace('\'', "''");
    let script = format!(
        r#"
$env:WORKTRUNK_BIN = '{mock_bin_escaped}'
{wrapper}
$PSNativeCommandUseErrorActionPreference = $true
$ErrorActionPreference = 'Stop'
try {{ wt switch feature; Write-Output "threw=False" }} catch {{ Write-Output "threw=True" }}
Write-Output "code=$LASTEXITCODE"
Write-Output "pwd=$((Get-Location).Path)"
"#
    );

    let output = crate::common::command_with_wt_env("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .env("TMP", &cd_temp)
        .env("TEMP", &cd_temp)
        .env("TMPDIR", &cd_temp)
        .env("WORKTRUNK_TEST_TARGET", &target)
        .output()
        .expect("Failed to run pwsh");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let context = format!("stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("threw=True"), "{context}");
    assert!(stdout.contains("code=3"), "{context}");
    assert!(
        stdout.contains(&format!("pwd={}", target.display())),
        "the directive must still apply.\n{context}"
    );
    let left: Vec<_> = std::fs::read_dir(&cd_temp)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "cd file left behind: {left:?}\n{context}");
}

/// Write a `wt` into `dir` that appends `<label> <args>` to the file named by
/// `WORKTRUNK_TEST_CALL_LOG`, so the log shows which `wt` each call reached.
fn write_logging_wt(dir: &std::path::Path, label: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("wt");
        std::fs::write(
            &path,
            format!("#!/bin/sh\nprintf '%s\\n' \"{label} $*\" >> \"$WORKTRUNK_TEST_CALL_LOG\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(windows)]
    std::fs::write(
        dir.join("wt.cmd"),
        format!("@echo off\r\n>>\"%WORKTRUNK_TEST_CALL_LOG%\" echo {label} %*\r\n"),
    )
    .unwrap();
}

/// Windows Terminal installs its own `wt.exe` in `WindowsApps`, which can come
/// before worktrunk on PATH. The completion step that runs as the integration
/// loads, and every wrapper call, must reach the worktrunk after it. With only
/// Windows Terminal's on PATH, the wrapper fails instead of running it.
///
/// The completion step is the call with no arguments.
#[test]
fn test_powershell_skips_windows_terminal_wt() {
    let temp_dir = worktrunk::testing::test_tempdir();
    let terminal_dir = temp_dir.path().join("WindowsApps");
    let worktrunk_dir = temp_dir.path().join("worktrunk");
    let call_log = temp_dir.path().join("calls.log");
    for (dir, label) in [
        (&terminal_dir, "windows-terminal"),
        (&worktrunk_dir, "worktrunk"),
    ] {
        std::fs::create_dir(dir).unwrap();
        write_logging_wt(dir, label);
    }

    let wrapper = ShellInit::with_prefix(Shell::PowerShell, "wt".to_string())
        .generate()
        .unwrap();
    let quote = |path: &std::path::Path| path.display().to_string().replace('\'', "''");
    let terminal = quote(&terminal_dir);
    let worktrunk = quote(&worktrunk_dir);
    let script = format!(
        r#"
$env:PATH = '{terminal}' + [IO.Path]::PathSeparator + '{worktrunk}' + [IO.Path]::PathSeparator + $env:PATH
{wrapper}
wt --version
$env:PATH = '{terminal}'
$failure = wt --version 2>&1
Write-Output "exit=$LASTEXITCODE error=$failure"
exit 0
"#
    );

    let output = crate::common::command_with_wt_env("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .env("WORKTRUNK_TEST_CALL_LOG", &call_log)
        .env_remove("WORKTRUNK_BIN")
        .output()
        .expect("Failed to run pwsh");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "pwsh command failed.\nstdout: {stdout}\nstderr: {stderr}",
    );

    let calls = std::fs::read_to_string(&call_log).unwrap_or_default();
    let calls: Vec<&str> = calls.lines().map(str::trim).collect();
    assert_eq!(
        calls,
        ["worktrunk", "worktrunk --version"],
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(
        stdout.trim(),
        "exit=127 error=wt: worktrunk not found on PATH; a wt.exe in WindowsApps is Windows Terminal's",
        "stderr: {stderr}"
    );
}

/// The installed `pwsh` decides where install writes on Unix: with
/// `XDG_CONFIG_HOME` pointing away from `~/.config`, the profile lands where
/// PowerShell loads it.
#[cfg(unix)]
#[test]
fn test_install_uses_profile_reported_by_pwsh() {
    let repo = crate::common::TestRepo::standard();
    let temp_home = crate::common::temp_home();
    let home = crate::common::canonical_temp_home(&temp_home);
    let custom_config = home.join("custom-config");

    let mut cmd = crate::common::wt_command();
    repo.configure_wt_cmd(&mut cmd);
    crate::common::set_temp_home_env(&mut cmd, temp_home.path());
    cmd.env("XDG_CONFIG_HOME", &custom_config);
    cmd.env("WORKTRUNK_TEST_POWERSHELL_ENV", "1");
    cmd.args(["config", "shell", "install", "powershell", "--yes"])
        .current_dir(repo.root_path());
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let profile = custom_config.join("powershell/Microsoft.PowerShell_profile.ps1");
    let content = std::fs::read_to_string(&profile).unwrap();
    assert!(
        content.contains("wt config shell init powershell"),
        "{content}"
    );
    assert!(
        !home
            .join(".config/powershell/Microsoft.PowerShell_profile.ps1")
            .exists()
    );
}
