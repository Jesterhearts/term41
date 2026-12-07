#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

const DEFAULT_MAX_ENTRIES: usize = 1000;
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(750);
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_HISTORY_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellHistorySource {
    Bash,
    Zsh,
    Fish,
    PowerShell,
    Atuin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellHistoryEntry {
    pub command: String,
    pub source: ShellHistorySource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellHistoryOptions {
    pub max_entries: usize,
    pub timeout: Duration,
    pub prefer_atuin: bool,
}

impl Default for ShellHistoryOptions {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            timeout: DEFAULT_TIMEOUT,
            prefer_atuin: true,
        }
    }
}

#[derive(Debug)]
pub enum ShellHistoryError {
    UnsupportedShell(Option<OsString>),
    Command(io::Error),
    CommandTimedOut(String),
    CommandFailed(String),
    HistoryFileMissing,
    HistoryFileRead { path: PathBuf, error: io::Error },
}

impl fmt::Display for ShellHistoryError {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::UnsupportedShell(shell) => write!(f, "unsupported shell: {shell:?}"),
            Self::Command(error) => write!(f, "failed to run shell history command: {error}"),
            Self::CommandTimedOut(command) => {
                write!(f, "shell history command timed out: {command}")
            }
            Self::CommandFailed(command) => write!(f, "shell history command failed: {command}"),
            Self::HistoryFileMissing => write!(f, "no shell history file could be located"),
            Self::HistoryFileRead { path, error } => {
                write!(f, "failed to read history file {}: {error}", path.display())
            }
        }
    }
}

impl Error for ShellHistoryError {}

pub fn load_current_shell_history(
    options: &ShellHistoryOptions
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    let providers = current_history_providers(options);
    if providers.is_empty() {
        return Err(ShellHistoryError::UnsupportedShell(env::var_os("SHELL")));
    }

    let mut last_error = None;
    for provider in providers {
        match load_provider_history(provider, options) {
            Ok(entries) => return Ok(entries),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| ShellHistoryError::UnsupportedShell(env::var_os("SHELL"))))
}

pub fn detect_current_shell() -> Option<ShellHistorySource> {
    detect_shell_provider(env::var_os("SHELL").as_deref())
}

fn current_history_providers(options: &ShellHistoryOptions) -> Vec<ShellHistorySource> {
    let mut providers = Vec::new();
    if options.prefer_atuin && atuin_env_present() && command_on_path("atuin") {
        providers.push(ShellHistorySource::Atuin);
    }
    if let Some(provider) = detect_current_shell() {
        push_unique_provider(&mut providers, provider);
    }
    providers
}

fn push_unique_provider(
    providers: &mut Vec<ShellHistorySource>,
    provider: ShellHistorySource,
) {
    if !providers.contains(&provider) {
        providers.push(provider);
    }
}

fn detect_shell_provider(shell: Option<&OsStr>) -> Option<ShellHistorySource> {
    let shell = shell?;
    let name = Path::new(shell)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    match name.to_ascii_lowercase().as_str() {
        "bash" => Some(ShellHistorySource::Bash),
        "zsh" => Some(ShellHistorySource::Zsh),
        "fish" => Some(ShellHistorySource::Fish),
        "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe" => {
            Some(ShellHistorySource::PowerShell)
        }
        _ => None,
    }
}

fn load_provider_history(
    provider: ShellHistorySource,
    options: &ShellHistoryOptions,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    let entries = match provider {
        ShellHistorySource::Bash => load_file_history(provider, options)?,
        ShellHistorySource::Zsh => load_file_history(provider, options)?,
        ShellHistorySource::Fish => load_fish_history(options)?,
        ShellHistorySource::PowerShell => load_powershell_history(options)?,
        ShellHistorySource::Atuin => load_atuin_history(options)?,
    };
    Ok(entries)
}

fn load_file_history(
    provider: ShellHistorySource,
    options: &ShellHistoryOptions,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    let history_file = history_file_path(provider).ok_or(ShellHistoryError::HistoryFileMissing)?;
    let raw = read_history_tail(&history_file)?;
    let commands = match provider {
        ShellHistorySource::Bash => parse_bash_history(&String::from_utf8_lossy(&raw)),
        ShellHistorySource::Zsh => parse_zsh_history(&decode_zsh_metafied(&raw)),
        _ => Vec::new(),
    };
    Ok(entries(provider, commands, options.max_entries))
}

fn history_file_path(provider: ShellHistorySource) -> Option<PathBuf> {
    if let Some(path) = env::var_os("HISTFILE") {
        return (!path.is_empty()).then(|| PathBuf::from(path));
    }
    match provider {
        ShellHistorySource::Bash => Some(PathBuf::from(env::var_os("HOME")?).join(".bash_history")),
        ShellHistorySource::Zsh => {
            let directory = env::var_os("ZDOTDIR").or_else(|| env::var_os("HOME"))?;
            Some(PathBuf::from(directory).join(".zsh_history"))
        }
        _ => None,
    }
}

fn read_history_tail(path: &Path) -> Result<Vec<u8>, ShellHistoryError> {
    fn read(path: &Path) -> io::Result<Vec<u8>> {
        let mut file = fs::File::open(path)?;
        let start = file.metadata()?.len().saturating_sub(MAX_HISTORY_BYTES - 1);
        file.seek(SeekFrom::Start(start.saturating_sub(1)))?;
        let mut bytes = Vec::new();
        file.take(MAX_HISTORY_BYTES).read_to_end(&mut bytes)?;
        if start != 0 {
            let first_complete = bytes
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |end| end + 1);
            bytes.drain(..first_complete);
        }
        Ok(bytes)
    }
    read(path).map_err(|error| ShellHistoryError::HistoryFileRead {
        path: path.to_owned(),
        error,
    })
}

fn decode_zsh_metafied(raw: &[u8]) -> String {
    let mut raw = raw.iter().copied();
    let mut decoded = Vec::new();
    while let Some(byte) = raw.next() {
        let byte = if byte == 0x83 {
            let Some(next) = raw.next() else {
                break;
            };
            next ^ 0x20
        } else {
            byte
        };
        decoded.push(byte);
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn load_fish_history(
    options: &ShellHistoryOptions
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    let max = options.max_entries.max(1).to_string();
    let script = format!("history search --reverse --null --max {max}");
    let shell = env::var_os("SHELL").unwrap_or_else(|| OsString::from("fish"));
    let output = run_command(
        shell,
        ["--no-config", "-c", script.as_str()],
        options.timeout,
    )?;
    Ok(entries(
        ShellHistorySource::Fish,
        parse_null_or_line_separated_history(&output.stdout),
        options.max_entries,
    ))
}

fn load_powershell_history(
    options: &ShellHistoryOptions
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    let shell = env::var_os("SHELL").ok_or(ShellHistoryError::UnsupportedShell(None))?;
    let output = run_command(
        shell,
        [
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-PSReadLineOption).HistorySavePath",
        ],
        options.timeout,
    )?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let history_file = stdout
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map(PathBuf::from)
        .ok_or(ShellHistoryError::HistoryFileMissing)?;
    let raw = read_history_tail(&history_file)?;
    Ok(entries(
        ShellHistorySource::PowerShell,
        parse_powershell_history(&String::from_utf8_lossy(&raw)),
        options.max_entries,
    ))
}

fn load_atuin_history(
    options: &ShellHistoryOptions
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    let output = run_command(
        "atuin",
        [
            "history",
            "list",
            "--reverse",
            "--print0",
            "--format",
            "{command}",
        ],
        options.timeout,
    )?;
    Ok(entries(
        ShellHistorySource::Atuin,
        parse_null_or_line_separated_history(&output.stdout),
        options.max_entries,
    ))
}

fn entries(
    source: ShellHistorySource,
    commands: Vec<String>,
    max_entries: usize,
) -> Vec<ShellHistoryEntry> {
    let mut seen = HashSet::new();
    let mut out: Vec<_> = commands
        .iter()
        .rev()
        .filter(|command| seen.insert(command.as_str()))
        .take(max_entries.max(1))
        .map(|command| ShellHistoryEntry {
            command: command.clone(),
            source,
        })
        .collect();
    out.reverse();
    out
}

fn parse_bash_history(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut entries = raw.lines().peekable();
    while let Some(line) = entries.next_if(|line| !is_bash_timestamp(line)) {
        push_history_command(&mut out, line);
    }
    while entries.next().is_some() {
        let mut lines = Vec::new();
        while let Some(line) = entries.next_if(|line| !is_bash_timestamp(line)) {
            lines.push(line);
        }
        push_history_command(&mut out, &lines.join("\n"));
    }
    out
}

fn parse_zsh_history(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let command = line
            .strip_prefix(": ")
            .and_then(|line| line.split_once(';').map(|(_, command)| command))
            .unwrap_or(line);
        push_history_command(&mut out, command);
    }
    out
}

fn parse_powershell_history(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim_end)
        .filter(|command| !command.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_null_or_line_separated_history(raw: &[u8]) -> Vec<String> {
    if raw.contains(&0) {
        return raw
            .split(|byte| *byte == 0)
            .filter_map(|bytes| String::from_utf8(bytes.to_vec()).ok())
            .filter(|command| !command.trim().is_empty())
            .collect();
    }
    String::from_utf8_lossy(raw)
        .lines()
        .map(str::to_owned)
        .filter(|command| !command.trim().is_empty())
        .collect()
}

fn is_bash_timestamp(line: &str) -> bool {
    line.strip_prefix('#').is_some_and(|timestamp| {
        !timestamp.is_empty() && timestamp.chars().all(|ch| ch.is_ascii_digit())
    })
}

fn push_history_command(
    out: &mut Vec<String>,
    command: &str,
) {
    if !command.trim().is_empty() {
        out.push(command.to_owned());
    }
}

fn atuin_env_present() -> bool {
    env::var_os("ATUIN_SESSION").is_some() || env::var_os("ATUIN_HISTORY_ID").is_some()
}

fn command_on_path(command: &str) -> bool {
    let Some(paths) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&paths).any(|path| path.join(command).is_file())
}

#[derive(Debug)]
struct CommandOutput {
    stdout: Vec<u8>,
}

fn run_command<I, S>(
    command: impl AsRef<OsStr>,
    args: I,
    timeout: Duration,
) -> Result<CommandOutput, ShellHistoryError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let command_name = command.as_ref().to_string_lossy().to_string();
    let mut child = Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(ShellHistoryError::Command)?;

    let started = Instant::now();
    let stdout = child.stdout.take().expect("child stdout is piped");
    let (send, received) = mpsc::channel();
    let reader = thread::Builder::new()
        .name("shell-history-stdout".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let result = stdout
                .take(MAX_HISTORY_BYTES + 1)
                .read_to_end(&mut bytes)
                .and_then(|_| {
                    if bytes.len() as u64 > MAX_HISTORY_BYTES {
                        return Err(io::Error::other(
                            "shell history output exceeds the size limit",
                        ));
                    }
                    Ok(bytes)
                });
            let _ = send.send(result);
        });
    let result = reader
        .map_err(ShellHistoryError::Command)
        .and_then(|_| wait_for_command(&mut child, command_name, started, timeout, received));
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn wait_for_command(
    child: &mut std::process::Child,
    command_name: String,
    started: Instant,
    timeout: Duration,
    stdout: mpsc::Receiver<io::Result<Vec<u8>>>,
) -> Result<CommandOutput, ShellHistoryError> {
    let timed_out = || ShellHistoryError::CommandTimedOut(command_name.clone());
    loop {
        if let Some(status) = child.try_wait().map_err(ShellHistoryError::Command)? {
            if !status.success() {
                return Err(ShellHistoryError::CommandFailed(command_name));
            }
            let bytes = stdout
                .recv_timeout(timeout.saturating_sub(started.elapsed()))
                .map_err(|error| match error {
                    mpsc::RecvTimeoutError::Timeout => timed_out(),
                    mpsc::RecvTimeoutError::Disconnected => {
                        ShellHistoryError::Command(io::Error::other("stdout reader stopped"))
                    }
                })?
                .map_err(ShellHistoryError::Command)?;
            return Ok(CommandOutput { stdout: bytes });
        }
        let remaining = timeout
            .checked_sub(started.elapsed())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(timed_out)?;
        thread::sleep(CHILD_POLL_INTERVAL.min(remaining));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bash_history_with_optional_timestamps() {
        assert_eq!(
            parse_bash_history("cargo check\n#1710000000\ncargo test\n"),
            ["cargo check", "cargo test"]
        );
    }

    #[test]
    fn timestamps_delimit_multiline_bash_entries() {
        assert_eq!(
            parse_bash_history(
                "old\n#1710000000\nfor x in a b; do\n\n  echo \
                 \"$x\"\ndone\n#1710000001\nnext\n#1710000002\n"
            ),
            ["old", "for x in a b; do\n\n  echo \"$x\"\ndone", "next"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn command_stdout_can_exceed_pipe_capacity() {
        let output = run_command(
            "head",
            ["-c", "1048576", "/dev/zero"],
            Duration::from_secs(3),
        )
        .unwrap();
        assert_eq!(output.stdout.len(), 1_048_576);
    }

    #[cfg(unix)]
    #[test]
    fn command_timeout_does_not_wait_for_stdout() {
        let error = run_command("sleep", ["5"], Duration::from_millis(30)).unwrap_err();
        assert!(matches!(error, ShellHistoryError::CommandTimedOut(_)));
    }

    #[cfg(unix)]
    #[test]
    fn command_timeout_also_applies_to_stdout_after_child_exits() {
        let mut child = Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        assert!(child.wait().unwrap().success());

        // Keep the reader connected without sending EOF, as when a descendant
        // still holds the writing end of stdout.
        let error = thread::scope(|scope| {
            let (reader, stdout) = mpsc::channel();
            let (finished, result) = mpsc::channel();
            scope.spawn(move || {
                let result = wait_for_command(
                    &mut child,
                    "sh".to_owned(),
                    Instant::now(),
                    Duration::ZERO,
                    stdout,
                );
                let _ = finished.send(result);
            });
            let result = result.recv_timeout(Duration::from_secs(5));
            drop(reader);
            result.expect("stdout deadline did not return").unwrap_err()
        });
        assert!(matches!(error, ShellHistoryError::CommandTimedOut(_)));
    }

    #[test]
    fn parses_zsh_extended_and_plain_history() {
        assert_eq!(
            parse_zsh_history(": 1710000000:0;cargo check\ncargo test\n"),
            ["cargo check", "cargo test"]
        );
    }

    #[test]
    fn parses_powershell_psreadline_history() {
        assert_eq!(
            parse_powershell_history("Get-ChildItem\r\ncargo test  \r\n\n"),
            ["Get-ChildItem", "cargo test"]
        );
    }

    #[test]
    fn parses_null_separated_history() {
        assert_eq!(
            parse_null_or_line_separated_history(b"cargo check\0cargo test\0"),
            ["cargo check", "cargo test"]
        );
    }

    #[test]
    fn limits_to_most_recent_entries() {
        let entries = entries(
            ShellHistorySource::Bash,
            vec!["one".to_owned(), "two".to_owned(), "three".to_owned()],
            2,
        );
        assert_eq!(
            entries
                .into_iter()
                .map(|entry| entry.command)
                .collect::<Vec<_>>(),
            ["two", "three"]
        );
    }

    #[test]
    fn dedupes_to_latest_command_position() {
        let entries = entries(
            ShellHistorySource::Bash,
            vec!["one".to_owned(), "two".to_owned(), "one".to_owned()],
            100,
        );
        assert_eq!(
            entries
                .into_iter()
                .map(|entry| entry.command)
                .collect::<Vec<_>>(),
            ["two", "one"]
        );
    }

    #[test]
    fn detects_supported_shell_from_path() {
        assert_eq!(
            detect_shell_provider(Some(OsStr::new("/usr/bin/fish"))),
            Some(ShellHistorySource::Fish)
        );
        assert_eq!(
            detect_shell_provider(Some(OsStr::new("/usr/bin/pwsh"))),
            Some(ShellHistorySource::PowerShell)
        );
        assert_eq!(
            detect_shell_provider(Some(OsStr::new("powershell.exe"))),
            Some(ShellHistorySource::PowerShell)
        );
    }
}
