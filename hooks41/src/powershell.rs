use std::ffi::OsString;
use std::io;
use std::path::Path;

use crate::HookedCommand;
use crate::write_hook;

const POWERSHELL_HOOK: &str = r#"
if (-not (Get-Variable -Name __TERM41_SHELL_INTEGRATION_INSTALLED -Scope Global -ValueOnly -ErrorAction Ignore)) {
    $global:__TERM41_SHELL_INTEGRATION_INSTALLED = $true
    $global:__term41PromptSeen = $false
    $global:__term41PromptSerial = 0L
    $global:__term41ReadingLine = $false
    $global:__term41CommandRunning = $false
    $global:__term41PreviousNativeExit = $null
    $global:__term41PreviousError = $null
    $global:__term41OriginalPrompt = (Get-Command prompt -CommandType Function).ScriptBlock
    $global:__term41OriginalPSConsoleHostReadLine = $null
    $term41ReadLineCommand = Get-Command PSConsoleHostReadLine -CommandType Function -ErrorAction Ignore
    if ($null -ne $term41ReadLineCommand) {
        $global:__term41OriginalPSConsoleHostReadLine = $term41ReadLineCommand.ScriptBlock
    }

    function global:__term41PercentEncodePath {
        param([string] $Path)

        $term41Builder = [System.Text.StringBuilder]::new()
        foreach ($term41Byte in [System.Text.Encoding]::UTF8.GetBytes($Path)) {
            $term41Allowed =
                ($term41Byte -ge 0x30 -and $term41Byte -le 0x39) -or
                ($term41Byte -ge 0x41 -and $term41Byte -le 0x5A) -or
                ($term41Byte -ge 0x61 -and $term41Byte -le 0x7A) -or
                $term41Byte -eq 0x2D -or
                $term41Byte -eq 0x2E -or
                $term41Byte -eq 0x2F -or
                $term41Byte -eq 0x5F -or
                $term41Byte -eq 0x7E

            if ($term41Allowed) {
                [void] $term41Builder.Append([char] $term41Byte)
            } else {
                [void] $term41Builder.Append('%')
                [void] $term41Builder.Append($term41Byte.ToString('X2', [Globalization.CultureInfo]::InvariantCulture))
            }
        }

        $term41Builder.ToString()
    }

    function global:__term41PathUri([string] $term41File) {
        $term41Path = $term41File
        if ([IO.Path]::DirectorySeparatorChar -eq '\') {
            $term41Path = $term41Path.Replace('\', '/')
            if ($term41Path -match '^[A-Za-z]:/') {
                $term41Path = "/$term41Path"
            }
        }
        "file://localhost$(__term41PercentEncodePath $term41Path)"
    }

    function global:__term41PhysicalDirectory([System.IO.DirectoryInfo] $term41Dir, [int] $term41Links) {
        if ($term41Links -gt 40 -or -not $term41Dir.Exists) { return }
        if ($null -eq $term41Dir.Parent) { return $term41Dir.FullName }
        $term41Parent = __term41PhysicalDirectory $term41Dir.Parent $term41Links
        if (-not $term41Parent) { return }
        $term41Dir = [System.IO.DirectoryInfo]::new([System.IO.Path]::Combine($term41Parent, $term41Dir.Name))
        if ($term41Dir.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
            $term41Target = if ($term41Dir.PSObject.Methods['ResolveLinkTarget']) {
                $term41Dir.ResolveLinkTarget($false)
            } else {
                # Windows PowerShell exposes link targets through the provider.
                $term41Link = Get-Item -LiteralPath $term41Dir.FullName -Force -ErrorAction Stop
                $term41TargetName = @($term41Link.Target)[0]
                if ($term41TargetName) {
                    [System.IO.DirectoryInfo]::new([System.IO.Path]::Combine($term41Parent, $term41TargetName))
                }
            }
            if ($null -eq $term41Target) { return }
            return __term41PhysicalDirectory $term41Target ($term41Links + 1)
        }
        $term41Dir.FullName
    }

    function global:__term41EmitCwd {
        $term41Location = Get-Location
        if ($term41Location.Provider.Name -ne 'FileSystem') {
            [Console]::Write("$([char]27)]7;`a")
            return
        }
        $term41Logical = $term41Location.ProviderPath
        [Console]::Write("$([char]27)]7;$(__term41PathUri $term41Logical)`a")
        try {
            $term41Physical = __term41PhysicalDirectory ([System.IO.DirectoryInfo]::new($term41Logical)) 0
            if ($term41Physical) {
                [Console]::Write("$([char]27)]133;P;term41=@TERM41_PROMPT_TOKEN@;$(__term41PathUri $term41Physical)`a")
            }
        } catch {}
    }

    function global:__term41EmitHistoryPath {
        if (Get-Module -Name PSReadLine) {
            $term41HistoryOptions = Get-PSReadLineOption
            $term41HistoryPath = $term41HistoryOptions.HistorySavePath
            if ($term41HistoryOptions.HistorySaveStyle -eq 'SaveNothing') {
                [Console]::Write("$([char]27)]133;H;term41=@TERM41_PROMPT_TOKEN@;disabled`a")
                return
            }
            if ($term41HistoryPath) {
                [Console]::Write("$([char]27)]133;H;term41=@TERM41_PROMPT_TOKEN@;$(__term41PathUri $term41HistoryPath)`a")
            }
        }
    }

    function global:__term41EmitCommandStart {
        if (-not $global:__term41CommandRunning) {
            $global:__term41PreviousNativeExit = $ExecutionContext.SessionState.PSVariable.GetValue('global:LASTEXITCODE')
            $global:__term41PreviousError = if ($Error.Count -gt 0) { $Error[0] }
            [Console]::Write("$([char]27)]133;C;term41=@TERM41_PROMPT_TOKEN@;powershell-history-unknown`a")
            $global:__term41CommandRunning = $true
        }
    }

    function global:PSConsoleHostReadLine {
        $term41Line = if ($global:__term41ReadingLine = ($null -ne $global:__term41OriginalPSConsoleHostReadLine)) {
            try {
                & $global:__term41OriginalPSConsoleHostReadLine
            } finally {
                $global:__term41ReadingLine = $false
            }
        } else {
            [Console]::ReadLine()
        }

        if (-not [string]::IsNullOrWhiteSpace($term41Line)) {
            __term41EmitCommandStart
        }

        $term41Line
    }

    function global:prompt {
        # Evaluating the condition leaves $? intact for the original prompt.
        # Assigning a variable first would reset it.
        if ($?) {
            $term41PromptText = (& $global:__term41OriginalPrompt) -join ""
            $term41Exit = 0
        } else {
            $term41NativeExit, $term41Errors, $term41PromptText = $ExecutionContext.SessionState.PSVariable.GetValue('global:LASTEXITCODE'), $Error.GetRange(0, [Math]::Min(1, $Error.Count)), ((& $global:__term41OriginalPrompt) -join "")
            $term41Error = if ($term41Errors.Count -gt 0) { $term41Errors[0] }
            $term41NewError = $null -ne $term41Error -and -not [object]::ReferenceEquals($term41Error, $global:__term41PreviousError)
            $term41NativeError = $term41NewError -and $term41Error.Exception.GetType().Name -eq 'NativeCommandExitException'
            $term41NewNativeExit = -not [object]::ReferenceEquals($term41NativeExit, $global:__term41PreviousNativeExit)
            $term41Exit = if ($term41NewNativeExit -and $term41NativeExit -is [int] -and $term41NativeExit -ne 0 -and (-not $term41NewError -or $term41NativeError)) {
                $term41NativeExit
            } else {
                1
            }
        }

        if (-not $global:__term41ReadingLine -or -not $global:__term41PromptSeen) {
            if ($global:__term41PromptSeen -and $global:__term41CommandRunning) {
                [Console]::Write("$([char]27)]133;D;$term41Exit;term41=@TERM41_PROMPT_TOKEN@`a")
            }
            $global:__term41PromptSeen = $true
            $global:__term41CommandRunning = $false
            $global:__term41PromptSerial++
        }
        __term41EmitCwd
        __term41EmitHistoryPath
        [Console]::Write("$([char]27)]133;A;term41=@TERM41_PROMPT_TOKEN@;powershell=$global:__term41PromptSerial`a")
        "$term41PromptText$([char]27)]133;B;term41=@TERM41_PROMPT_TOKEN@`a"
    }

}
"#;

pub(super) fn install(
    temp_dir: &Path,
    shell_path: OsString,
    prompt_token: &str,
) -> io::Result<HookedCommand> {
    let hook_path = write_hook(temp_dir, "term41.ps1", POWERSHELL_HOOK, prompt_token)?;
    Ok(HookedCommand {
        program: shell_path,
        args: vec![
            OsString::from("-NoLogo"),
            OsString::from("-NoExit"),
            OsString::from("-Command"),
            OsString::from(concat!(
                "try { . $env:TERM41_POWERSHELL_HOOK } ",
                "catch [System.Management.Automation.PSSecurityException] { ",
                "Write-Warning 'term41: PowerShell blocked the startup hook. ",
                "This session continues without term41 hooks or its command editor.' ",
                "-WarningAction Continue; throw ",
                "} finally { Remove-Item Env:TERM41_POWERSHELL_HOOK }",
            )),
        ],
        env: vec![(OsString::from("TERM41_POWERSHELL_HOOK"), hook_path.into())],
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::create_temp_dir;
    use crate::tests::osc133_markers;

    #[test]
    #[ignore = "requires pwsh on PATH"]
    fn powershell_hook_loads_from_a_path_with_a_typographic_apostrophe() {
        let root = create_temp_dir().unwrap();
        let parent = root.join("O\u{2019}Neil");
        fs::create_dir(&parent).unwrap();
        let hook = install(&parent, OsString::from("pwsh"), "test").unwrap();
        let output = std::process::Command::new(hook.program)
            .args(["-NoProfile", "-NonInteractive"])
            .args(hook.args.iter().filter(|arg| *arg != "-NoExit"))
            .envs(hook.env)
            .output()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
    }

    #[test]
    #[ignore = "requires pwsh on PATH and permission to run a test .ps1 file"]
    fn powershell_hook_security_error_warns_and_keeps_the_shell_open() {
        use std::io::Write;
        use std::process::Command;
        use std::process::Stdio;

        let root = create_temp_dir().unwrap();
        let hook = install(&root, OsString::from("pwsh"), "test").unwrap();
        fs::write(
            root.join("term41.ps1"),
            "throw [System.Management.Automation.PSSecurityException]::new('simulated hook ' + \
             'denial')",
        )
        .unwrap();
        let mut child = Command::new(hook.program)
            .args(["-NoProfile", "-NonInteractive"])
            .args(hook.args)
            .envs(hook.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                b"if (Test-Path Env:TERM41_POWERSHELL_HOOK) { exit 1 }; 'term41-' + 'ready'; exit 0\n",
            )
            .unwrap();
        let output = child.wait_with_output().unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("term41: PowerShell blocked the startup hook."),
            "{output:?}"
        );
        assert!(stdout.contains("term41-ready"), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("simulated hook denial"),
            "{output:?}"
        );
    }

    #[test]
    #[ignore = "requires pwsh on PATH; run the PowerShell integration test explicitly"]
    fn powershell_hook_reports_prompt_and_command_lifecycle() {
        let script = format!(
            r#"
            $ErrorActionPreference = 'Stop'
            Set-StrictMode -Version Latest
            function global:prompt {{ if ($?) {{ 'success prompt> ' }} else {{ 'failure prompt> ' }} }}
            $global:term41TestRedraw = $true
            function global:PSConsoleHostReadLine {{
                if (-not $?) {{ [Console]::Write('readline failure;') }}
                if ($global:term41TestRedraw) {{
                    [Console]::Write((prompt))
                    [Console]::Write((prompt))
                    $global:term41TestRedraw = $false
                }}
                'echo sample'
            }}
            {hook}
            [Console]::Write((prompt))
            $line = PSConsoleHostReadLine
            if ($line -cne 'echo sample') {{ throw 'Hook changed the input line' }}
            [Console]::Write((prompt))
            $line = PSConsoleHostReadLine
            if (Get-Variable -Name LASTEXITCODE -Scope Global -ErrorAction Ignore) {{ throw 'Hook initialized LASTEXITCODE' }}
            $ErrorActionPreference = 'SilentlyContinue'
            $PSNativeCommandUseErrorActionPreference = $false
            $native = (Get-Process -Id $PID).Path
            & $native -NoProfile -NonInteractive -Command 'exit 23'
            [Console]::Write((prompt))
            $line = PSConsoleHostReadLine
            $errorCount = $Error.Count
            Get-Item -LiteralPath 'term41-path-that-does-not-exist' -ErrorAction Ignore
            [Console]::Write((prompt))
            if ($Error.Count -ne $errorCount -or $LASTEXITCODE -ne 23) {{ throw 'Hook changed the error state' }}
            $line = PSConsoleHostReadLine
            & $native -NoProfile -NonInteractive -Command 'exit 23'
            [Console]::Write((prompt))
            $line = PSConsoleHostReadLine
            Get-Item -LiteralPath 'term41-path-that-does-not-exist'
            [Console]::Write((prompt))
            $PSNativeCommandUseErrorActionPreference = $PSVersionTable.PSVersion -ge '7.4'
            $line = PSConsoleHostReadLine
            & $native -NoProfile -NonInteractive -Command 'exit 23'
            [Console]::Write((prompt))
            & $native -NoProfile -NonInteractive -Command 'exit 23'
            $line = PSConsoleHostReadLine
            "#,
            hook = crate::render_hook(POWERSHELL_HOOK, "test-token"),
        );
        let output = std::process::Command::new("pwsh")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &script,
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .expect("run PowerShell prompt hook test");
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            stdout
                .matches("success prompt> \x1b]133;B;term41=test-token\x07")
                .count(),
            4
        );
        assert_eq!(
            stdout
                .matches("failure prompt> \x1b]133;B;term41=test-token\x07")
                .count(),
            5
        );
        assert_eq!(stdout.matches("readline failure;").count(), 1);
        let end_prompt = "B;term41=test-token";
        let start_command = "C;term41=test-token;powershell-history-unknown";
        assert_eq!(
            osc133_markers(&stdout),
            [
                "A;term41=test-token;powershell=1",
                end_prompt,
                "A;term41=test-token;powershell=1",
                end_prompt,
                "A;term41=test-token;powershell=1",
                end_prompt,
                start_command,
                "D;0;term41=test-token",
                "A;term41=test-token;powershell=2",
                end_prompt,
                start_command,
                "D;23;term41=test-token",
                "A;term41=test-token;powershell=3",
                end_prompt,
                start_command,
                "D;1;term41=test-token",
                "A;term41=test-token;powershell=4",
                end_prompt,
                start_command,
                "D;23;term41=test-token",
                "A;term41=test-token;powershell=5",
                end_prompt,
                start_command,
                "D;1;term41=test-token",
                "A;term41=test-token;powershell=6",
                end_prompt,
                start_command,
                "D;23;term41=test-token",
                "A;term41=test-token;powershell=7",
                end_prompt,
                start_command,
            ]
        );
        assert!(stdout.split('\x07').any(|part| {
            part.contains("\x1b]7;file://localhost") && part.ends_with("/hooks41")
        }));
    }

    #[test]
    #[ignore = "requires pwsh and PSReadLine on PATH"]
    fn powershell_hook_reports_the_effective_psreadline_path() {
        let root = create_temp_dir().unwrap();
        let history = root.join("profile history.txt");
        let script = format!(
            r#"
            $ErrorActionPreference = 'Stop'
            $global:__TERM41_SHELL_INTEGRATION_INSTALLED = $false
            Import-Module PSReadLine
            $global:term41TestHandlerCalls = 0
            Set-PSReadLineOption -HistorySavePath $env:TERM41_TEST_HISTORY -AddToHistoryHandler {{
                $global:term41TestHandlerCalls++
                'SkipAdding'
            }}
            $handler = (Get-PSReadLineOption).AddToHistoryHandler
            function global:PSConsoleHostReadLine {{ 'Write-Output sample' }}
            {hook}
            [Console]::Write((prompt))
            $line = PSConsoleHostReadLine
            if ($line -cne 'Write-Output sample' -or $global:term41TestHandlerCalls -ne 0 -or
                -not [object]::ReferenceEquals($handler, (Get-PSReadLineOption).AddToHistoryHandler)) {{
                throw 'Hook changed or invoked the native history handler'
            }}
            Set-PSReadLineOption -HistorySaveStyle SaveNothing
            [Console]::Write((prompt))
            [Console]::Write("`n$(__term41PathUri $env:TERM41_TEST_URI_PATH)")
            "#,
            hook = crate::render_hook(POWERSHELL_HOOK, "test-token"),
        );
        let output = std::process::Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .env("TERM41_TEST_HISTORY", &history)
            .env(
                "TERM41_TEST_URI_PATH",
                if cfg!(windows) { r"C:\a\b" } else { r"/a\b" },
            )
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.split('\x07').any(|marker| {
            marker.contains("\x1b]133;H;term41=test-token;file://localhost/")
                && marker.ends_with("/profile%20history.txt")
        }));
        assert!(stdout.contains("\x1b]133;C;term41=test-token;powershell-history-unknown\x07"));
        assert!(stdout.contains("\x1b]133;H;term41=test-token;disabled\x07"));
        let expected = if cfg!(windows) {
            "file://localhost/C:/a/b"
        } else {
            "file://localhost/a%5Cb"
        };
        assert!(stdout.ends_with(expected), "{stdout:?}");
        fs::remove_dir_all(root).unwrap();
    }
}
