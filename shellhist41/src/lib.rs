#![deny(unsafe_code)]

mod bash;

use std::collections::HashSet;
use std::collections::VecDeque;
use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::hash::BuildHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::hash::RandomState;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use utils41::ReplayEligibility;
use utils41::replay_eligibility;

const DEFAULT_MAX_ENTRIES: usize = 1000;
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(750);
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_HISTORY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BASH_PREFIX_SCAN_BYTES: u64 = 16 * MAX_HISTORY_BYTES;
static BASH_HISTORY_PREFIXES: Mutex<VecDeque<BashHistoryPrefix>> = Mutex::new(VecDeque::new());

struct BashHistoryPrefix {
    path: PathBuf,
    stamp: HistoryFileStamp,
    marker: u8,
    has_timestamp: bool,
}

#[derive(PartialEq, Eq)]
struct HistoryFileStamp {
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(not(unix))]
    created: std::time::SystemTime,
}

impl HistoryFileStamp {
    fn from_metadata(metadata: &fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok()?,
            #[cfg(unix)]
            identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
            #[cfg(not(unix))]
            created: metadata.created().ok()?,
        })
    }
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BashHistoryFormat {
    Unframed,
    Lines,
    Timestamped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellHistoryOptions {
    pub max_entries: usize,
    /// With `Some`, skip unsupported controls and keep both the newest commands
    /// and the newest single-line commands. The value is the number of extra
    /// entries to keep in each group to cover duplicates from other sources.
    pub replay_headroom: Option<usize>,
    pub timeout: Duration,
    pub prefer_atuin: bool,
    pub bash_history_format: BashHistoryFormat,
    pub bash_timestamp_marker: u8,
}

impl Default for ShellHistoryOptions {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            replay_headroom: None,
            timeout: DEFAULT_TIMEOUT,
            prefer_atuin: true,
            bash_history_format: BashHistoryFormat::Unframed,
            bash_timestamp_marker: b'#',
        }
    }
}

/// The environment and initial directory of the shell whose history is read.
/// An explicit environment replaces the process environment, including absent
/// variables.
#[derive(Clone, Copy, Default)]
pub struct ShellHistoryContext<'a> {
    pub environment: Option<&'a [(OsString, OsString)]>,
    pub cwd: Option<&'a Path>,
}

impl ShellHistoryContext<'_> {
    pub fn has_atuin_session(self) -> bool {
        ["ATUIN_SESSION", "ATUIN_HISTORY_ID"]
            .into_iter()
            .any(|name| self.var(name).is_some_and(|value| !value.is_empty()))
    }

    fn var(
        self,
        name: &str,
    ) -> Option<OsString> {
        let Some(environment) = self.environment else {
            return env::var_os(name);
        };
        let name = OsStr::new(name);
        environment.iter().rev().find_map(|(key, value)| {
            let matches = if cfg!(windows) {
                key.eq_ignore_ascii_case(name)
            } else {
                key == name
            };
            matches.then(|| value.clone())
        })
    }

    fn shell(self) -> Option<OsString> {
        self.var("SHELL").or_else(|| {
            if cfg!(windows) {
                self.var("ComSpec")
            } else {
                None
            }
        })
    }

    fn working_directory(self) -> Option<PathBuf> {
        if let Some(cwd) = self.cwd {
            return Some(cwd.to_owned());
        }
        if self.environment.is_none() {
            return env::current_dir().ok();
        }
        self.home_directory()
    }

    /// Home directory from the session environment.
    pub fn home_directory(self) -> Option<PathBuf> {
        self.var("HOME")
            .filter(|home| !home.is_empty())
            .or_else(|| {
                if cfg!(windows) {
                    self.var("USERPROFILE")
                } else {
                    None
                }
            })
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    }

    fn resolve(
        self,
        path: &Path,
    ) -> Option<PathBuf> {
        if path.is_absolute() {
            Some(path.to_owned())
        } else {
            Some(self.working_directory()?.join(path))
        }
    }

    fn find_on_path(
        self,
        program: &str,
    ) -> Option<PathBuf> {
        let paths = self.var("PATH")?;
        let program = if cfg!(windows) && Path::new(program).extension().is_none() {
            OsString::from(format!("{program}.exe"))
        } else {
            OsString::from(program)
        };
        env::split_paths(&paths)
            .filter_map(|path| self.resolve(&path.join(&program)))
            .find(|path| is_executable(path))
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use rustix::fs::Access;
        use rustix::fs::AtFlags;
        use rustix::fs::CWD;
        use rustix::fs::accessat;
        metadata.is_file() && accessat(CWD, path, Access::EXEC_OK, AtFlags::EACCESS).is_ok()
    }
    #[cfg(not(unix))]
    metadata.is_file()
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
    load_shell_history(ShellHistoryContext::default(), options)
}

pub fn load_shell_history(
    context: ShellHistoryContext<'_>,
    options: &ShellHistoryOptions,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    let shell = context.shell();
    let last_error = match active_atuin_history(context, options) {
        Some(Ok(entries)) => return Ok(entries),
        Some(Err(error)) => Some(error),
        None => None,
    };

    match (detect_shell_provider(shell.as_deref()), shell) {
        (Some(provider @ (ShellHistorySource::Bash | ShellHistorySource::Zsh)), _) => {
            load_file_history(context, provider, options)
        }
        (Some(ShellHistorySource::Fish), Some(shell)) => load_fish_history(context, shell, options),
        (Some(ShellHistorySource::PowerShell), Some(shell)) => {
            load_powershell_history(context, shell, options)
        }
        (_, shell) => Err(last_error.unwrap_or(ShellHistoryError::UnsupportedShell(shell))),
    }
}

/// Read the history source reported by a shell. `None` means native file
/// history is disabled. An active Atuin session still takes precedence.
pub fn load_reported_shell_history(
    context: ShellHistoryContext<'_>,
    options: &ShellHistoryOptions,
    file: Option<(&Path, ShellHistorySource)>,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    if let Some((program, ShellHistorySource::Atuin)) = file {
        if !options.prefer_atuin {
            return Ok(Vec::new());
        }
        if !program.is_absolute() || program.file_stem() != Some(OsStr::new("atuin")) {
            return Err(ShellHistoryError::UnsupportedShell(None));
        }
        return load_atuin_history(context, program, options);
    }
    if let Some(Ok(entries)) = active_atuin_history(context, options) {
        return Ok(entries);
    }
    match file {
        Some((path, ShellHistorySource::Fish)) => {
            load_reported_fish_history(context, path, options)
        }
        Some((path, source)) => load_history_file(path, source, options),
        None => Ok(Vec::new()),
    }
}

fn active_atuin_history(
    context: ShellHistoryContext<'_>,
    options: &ShellHistoryOptions,
) -> Option<Result<Vec<ShellHistoryEntry>, ShellHistoryError>> {
    if !options.prefer_atuin || !context.has_atuin_session() {
        return None;
    }
    let program = context.find_on_path("atuin")?;
    Some(load_atuin_history(context, &program, options))
}

pub fn detect_current_shell() -> Option<ShellHistorySource> {
    detect_shell_provider(ShellHistoryContext::default().shell().as_deref())
}

fn detect_shell_provider(shell: Option<&OsStr>) -> Option<ShellHistorySource> {
    let shell = shell?;
    let name = Path::new(shell)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    match name.to_ascii_lowercase().as_str() {
        "bash" | "bash.exe" => Some(ShellHistorySource::Bash),
        "zsh" => Some(ShellHistorySource::Zsh),
        "fish" => Some(ShellHistorySource::Fish),
        "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe" => {
            Some(ShellHistorySource::PowerShell)
        }
        _ => None,
    }
}

fn load_file_history(
    context: ShellHistoryContext<'_>,
    provider: ShellHistorySource,
    options: &ShellHistoryOptions,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    let history_file = history_file_path(context, provider)
        .and_then(|path| context.resolve(&path))
        .ok_or(ShellHistoryError::HistoryFileMissing)?;
    load_history_file(&history_file, provider, options)
}

/// Read an effective history path reported by a running shell.
fn load_history_file(
    path: &Path,
    provider: ShellHistorySource,
    options: &ShellHistoryOptions,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    if !matches!(
        provider,
        ShellHistorySource::Bash | ShellHistorySource::Zsh | ShellHistorySource::PowerShell
    ) {
        return Err(ShellHistoryError::UnsupportedShell(None));
    }
    let raw = read_history_tail(path, provider, options)?;
    let mut recent = RecentCommands::new(options);
    let emit = |command: &str| recent.push(command);
    match provider {
        ShellHistorySource::Bash => visit_bash_history(
            &raw,
            options.bash_timestamp_marker,
            options.bash_history_format,
            emit,
        ),
        ShellHistorySource::Zsh => visit_zsh_history(
            &mark_invalid_history_bytes(&decode_zsh_metafied(&raw)),
            emit,
        ),
        ShellHistorySource::PowerShell => {
            visit_powershell_history(&mark_invalid_history_bytes(&raw), emit);
        }
        _ => unreachable!("file-backed shell validated above"),
    }
    Ok(recent.finish(provider))
}

fn history_file_path(
    context: ShellHistoryContext<'_>,
    provider: ShellHistorySource,
) -> Option<PathBuf> {
    if let Some(path) = context.var("HISTFILE") {
        return (!path.is_empty()).then(|| PathBuf::from(path));
    }
    match provider {
        ShellHistorySource::Bash => Some(PathBuf::from(context.var("HOME")?).join(".bash_history")),
        ShellHistorySource::Zsh => {
            let directory = context.var("ZDOTDIR").or_else(|| context.var("HOME"))?;
            Some(PathBuf::from(directory).join(".zsh_history"))
        }
        _ => None,
    }
}

fn read_history_tail(
    path: &Path,
    provider: ShellHistorySource,
    options: &ShellHistoryOptions,
) -> Result<Vec<u8>, ShellHistoryError> {
    fn read(
        path: &Path,
        provider: ShellHistorySource,
        options: &ShellHistoryOptions,
    ) -> io::Result<Vec<u8>> {
        #[cfg(unix)]
        let mut file = fs::File::from(rustix::fs::open(
            path,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )?);
        #[cfg(not(unix))]
        let mut file = fs::File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "history is not a regular file",
            ));
        }
        let start = metadata.len().saturating_sub(MAX_HISTORY_BYTES - 1);
        // Keep enough lookbehind to check for a continuation even when
        // the cutoff lands just after its newline.
        let continuation = match provider {
            ShellHistorySource::Zsh => Some(b'\\'),
            ShellHistorySource::PowerShell => Some(b'`'),
            _ => None,
        };
        let read_from = start.saturating_sub(if continuation.is_some() { 3 } else { 1 });
        file.seek(SeekFrom::Start(read_from))?;
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_HISTORY_BYTES - 1 + start - read_from)
            .read_to_end(&mut bytes)?;
        if start != 0 {
            let mut first_complete =
                complete_history_start(&bytes, (start - read_from) as usize, continuation);
            if provider == ShellHistorySource::Bash && first_complete < bytes.len() {
                let complete_offset = read_from + first_complete as u64;
                // Either Bash scan needs the discarded prefix to distinguish
                // timestamps from payload. Check the budget before either read.
                if complete_offset > MAX_BASH_PREFIX_SCAN_BYTES {
                    first_complete = bytes.len();
                } else if options.bash_history_format != BashHistoryFormat::Lines
                    || cached_bash_prefix(
                        path,
                        &metadata,
                        &mut file,
                        complete_offset,
                        options.bash_timestamp_marker,
                    )?
                {
                    first_complete += bash::timestamped_tail_start(
                        &mut file,
                        complete_offset,
                        &bytes[first_complete..],
                        options.bash_timestamp_marker,
                        options.bash_history_format,
                    )?;
                }
            }
            bytes.drain(..first_complete);
        }
        Ok(bytes)
    }
    read(path, provider, options).map_err(|error| ShellHistoryError::HistoryFileRead {
        path: path.to_owned(),
        error,
    })
}

fn cached_bash_prefix(
    path: &Path,
    metadata: &fs::Metadata,
    file: &mut fs::File,
    end: u64,
    marker: u8,
) -> io::Result<bool> {
    let Some(stamp) = HistoryFileStamp::from_metadata(metadata) else {
        return bash_prefix_has_timestamp(file, end, marker);
    };
    if let Some(cached) = BASH_HISTORY_PREFIXES
        .lock()
        .unwrap()
        .iter()
        .find(|cached| cached.path == path && cached.stamp == stamp && cached.marker == marker)
    {
        return Ok(cached.has_timestamp);
    }
    let has_timestamp = bash_prefix_has_timestamp(file, end, marker)?;
    let mut cache = BASH_HISTORY_PREFIXES.lock().unwrap();
    cache
        .retain(|cached| cached.path != path || (cached.stamp == stamp && cached.marker != marker));
    cache.push_front(BashHistoryPrefix {
        path: path.to_owned(),
        stamp,
        marker,
        has_timestamp,
    });
    cache.truncate(16);
    Ok(has_timestamp)
}

fn bash_prefix_has_timestamp(
    file: &mut fs::File,
    end: u64,
    marker: u8,
) -> io::Result<bool> {
    file.rewind()?;
    let mut prefix = BufReader::new(file.take(end));
    let mut first = [0];
    while prefix.read(&mut first)? != 0 {
        if first[0] == marker && marker != b'\n' {
            let mut saw_digit = false;
            while prefix.read(&mut first)? != 0 {
                if !first[0].is_ascii_digit() {
                    break;
                }
                saw_digit = true;
            }
            if first[0] == b'\r' && prefix.read(&mut first)? == 0 {
                return Ok(false);
            }
            if saw_digit && first[0] == b'\n' {
                return Ok(true);
            }
        }
        if first[0] != b'\n' {
            prefix.skip_until(b'\n')?;
        }
    }
    Ok(false)
}

fn complete_history_start(
    bytes: &[u8],
    cutoff: usize,
    continuation: Option<u8>,
) -> usize {
    bytes
        .iter()
        .enumerate()
        .skip(cutoff.saturating_sub(1))
        .filter_map(|(index, &byte)| (byte == b'\n').then_some(index))
        .find(|&newline| {
            let before = &bytes[..newline];
            let before = before.strip_suffix(b"\r").unwrap_or(before);
            continuation.is_none_or(|marker| before.last() != Some(&marker))
        })
        .map_or(bytes.len(), |newline| newline + 1)
}

fn strip_line_ending(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\n")
        .map_or(line, |line| line.strip_suffix(b"\r").unwrap_or(line))
}

fn decode_zsh_metafied(raw: &[u8]) -> Vec<u8> {
    let mut raw = raw.iter().copied().peekable();
    let mut decoded = Vec::with_capacity(raw.len());
    while let Some(byte) = raw.next() {
        let byte = if byte == 0x83 {
            // Zsh metafies NUL and non-ASCII bytes. In particular, a
            // damaged escape must not consume the physical line ending.
            raw.next_if(|&next| next == 0x20 || !next.is_ascii())
                .map_or(0, |next| next ^ 0x20)
        } else {
            byte
        };
        decoded.push(byte);
    }
    decoded
}

fn mark_invalid_history_bytes(raw: &[u8]) -> String {
    let mut text = String::with_capacity(raw.len());
    for chunk in raw.utf8_chunks() {
        text.push_str(chunk.valid());
        if !chunk.invalid().is_empty() {
            // Keep the record boundary so a bad line invalidates its whole
            // multiline command. A NUL cannot appear in executable shell text.
            text.push('\0');
        }
    }
    text
}

#[cfg(test)]
#[test]
fn malformed_records_do_not_turn_into_unicode_replacement_characters() {
    let bash = b"#1710000000\nprintf 'first\nfile-\xff'\n#1710000001\nprintf 'file-\xfe'\n#1710000002\nprintf 'file-\xef\xbf\xbd'\n";
    let zsh = b": 1710000000:0;printf 'first\\\nfile-\xff'\n: 1710000001:0;printf 'file-\xfe'\n: 1710000002:0;printf 'file-\xef\xbf\xbd'\n";
    assert_eq!(
        parse_bash_history(bash, b'#', BashHistoryFormat::Timestamped),
        ["printf 'file-\u{fffd}'"]
    );
    assert_eq!(
        parse_zsh_history(&mark_invalid_history_bytes(&decode_zsh_metafied(zsh))),
        ["printf 'file-\u{fffd}'"]
    );
}

fn load_fish_history(
    context: ShellHistoryContext<'_>,
    shell: OsString,
    options: &ShellHistoryOptions,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    load_command_history(context, &shell, ShellHistorySource::Fish, options)
}

fn load_reported_fish_history(
    context: ShellHistoryContext<'_>,
    history: &Path,
    options: &ShellHistoryOptions,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    let session = history
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_suffix("_history"))
        .filter(|name| !name.is_empty())
        .ok_or(ShellHistoryError::HistoryFileMissing)?;
    let data_home = history
        .parent()
        .filter(|dir| dir.file_name() == Some(OsStr::new("fish")))
        .and_then(Path::parent)
        .ok_or(ShellHistoryError::HistoryFileMissing)?;
    let shell = context
        .shell()
        .filter(|shell| detect_shell_provider(Some(shell)) == Some(ShellHistorySource::Fish))
        .or_else(|| context.find_on_path("fish").map(PathBuf::into_os_string))
        .ok_or(ShellHistoryError::UnsupportedShell(None))?;
    let mut environment = context
        .environment
        .map_or_else(|| env::vars_os().collect(), <[_]>::to_vec);
    environment.retain(|(key, _)| key != "XDG_DATA_HOME" && key != "fish_history");
    environment.push(("XDG_DATA_HOME".into(), data_home.as_os_str().to_owned()));
    environment.push(("fish_history".into(), session.into()));
    load_fish_history(
        ShellHistoryContext {
            environment: Some(&environment),
            ..context
        },
        shell,
        options,
    )
}

fn load_powershell_history(
    context: ShellHistoryContext<'_>,
    shell: OsString,
    options: &ShellHistoryOptions,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    let output = run_command(
        context,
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
        .and_then(|line| context.resolve(Path::new(line)))
        .ok_or(ShellHistoryError::HistoryFileMissing)?;
    load_history_file(&history_file, ShellHistorySource::PowerShell, options)
}

/// Read an effective PSReadLine history path reported by the running shell.
pub fn load_powershell_history_file(
    path: &Path,
    limit: usize,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    load_history_file(
        path,
        ShellHistorySource::PowerShell,
        &ShellHistoryOptions {
            max_entries: limit,
            ..Default::default()
        },
    )
}

fn load_atuin_history(
    context: ShellHistoryContext<'_>,
    program: &Path,
    options: &ShellHistoryOptions,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    load_command_history(
        context,
        program.as_os_str(),
        ShellHistorySource::Atuin,
        options,
    )
}

fn load_command_history(
    context: ShellHistoryContext<'_>,
    program: &OsStr,
    source: ShellHistorySource,
    options: &ShellHistoryOptions,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    let mut limit = options.max_entries.clamp(1, i64::MAX as usize);
    let started = Instant::now();
    let mut previous = None;
    loop {
        let timeout = options.timeout.saturating_sub(started.elapsed());
        let requested = limit.to_string();
        let output = match source {
            ShellHistorySource::Fish => {
                let script = format!("history search --reverse --null --max {requested}");
                run_command(context, program, ["--no-config", "-c", &script], timeout)
            }
            ShellHistorySource::Atuin => {
                // Atuin selects the newest records and prints oldest first.
                // Its --reverse flag would select the oldest records instead.
                run_command(
                    context,
                    program,
                    [
                        "search",
                        "--limit",
                        &requested,
                        "--print0",
                        "--format",
                        "{command}",
                        "",
                    ],
                    timeout,
                )
            }
            _ => unreachable!("only Fish and Atuin return command records"),
        };
        let output = match output {
            Ok(output) => output,
            Err(error) => return previous.ok_or(error),
        };
        let mut recent = RecentCommands::new(options);
        let mut record_count = 0;
        for record in provider_records(&output.stdout) {
            record_count += 1;
            if let Some(command) = record {
                recent.push(command);
            }
        }
        let desired = recent.limit;
        let entries = recent.finish(source);
        let next_limit = limit.saturating_mul(2).max(desired).min(i64::MAX as usize);
        if options.replay_headroom.is_none()
            || record_count < limit
            || entries
                .iter()
                .filter(|entry| replay_eligibility(&entry.command) == ReplayEligibility::SingleLine)
                .count()
                >= desired
            || next_limit == limit
            || started.elapsed() >= options.timeout
        {
            return Ok(entries);
        }
        // The provider limits raw records, so a full response might still
        // leave room after filtering. Keep the last successful subset if
        // the next request hits the time or output-size budget.
        previous = Some(entries);
        limit = next_limit;
    }
}

struct RecentCommands {
    commands: Vec<RecentCommand>,
    hash_builder: RandomState,
    limit: usize,
    keep_single_line_fallback: bool,
}

#[derive(Eq)]
struct RecentCommand {
    text: String,
    text_hash: u64,
    single_line: bool,
}

impl PartialEq for RecentCommand {
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        self.text_hash == other.text_hash && self.text == other.text
    }
}

impl Hash for RecentCommand {
    fn hash<H: Hasher>(
        &self,
        state: &mut H,
    ) {
        // A retained command can survive many compactions of newer records.
        self.text_hash.hash(state);
    }
}

impl RecentCommands {
    fn new(options: &ShellHistoryOptions) -> Self {
        Self {
            commands: Vec::new(),
            hash_builder: RandomState::new(),
            limit: options
                .max_entries
                .saturating_add(options.replay_headroom.unwrap_or(0))
                .max(1),
            keep_single_line_fallback: options.replay_headroom.is_some(),
        }
    }

    fn push(
        &mut self,
        command: &str,
    ) {
        let single_line = if self.keep_single_line_fallback {
            match replay_eligibility(command) {
                ReplayEligibility::SingleLine => true,
                ReplayEligibility::Multiline => false,
                ReplayEligibility::Blank | ReplayEligibility::UnsupportedControl => return,
            }
        } else {
            false
        };
        self.commands.push(RecentCommand {
            text: command.to_owned(),
            text_hash: self.hash_builder.hash_one(command),
            single_line,
        });
        // Compact a batch at a time so a full tail never needs a Vec of all
        // parsed records, and each scan removes at least half of the batch.
        let batch_size = if self.keep_single_line_fallback { 4 } else { 2 };
        if self.commands.len() >= self.limit.saturating_mul(batch_size) {
            self.compact();
        }
    }

    fn compact(&mut self) {
        self.commands.reverse();
        let mut seen = HashSet::new();
        let mut total = 0;
        let mut single_lines = 0;
        let keep: Vec<_> = self
            .commands
            .iter()
            .map(|command| {
                let needed =
                    total < self.limit || (command.single_line && single_lines < self.limit);
                if needed && seen.insert(command) {
                    total += 1;
                    single_lines += usize::from(command.single_line);
                    true
                } else {
                    false
                }
            })
            .collect();
        let mut keep = keep.into_iter();
        self.commands.retain(|_| keep.next().unwrap());
        self.commands.reverse();
    }

    fn finish(
        mut self,
        source: ShellHistorySource,
    ) -> Vec<ShellHistoryEntry> {
        self.compact();
        self.commands
            .into_iter()
            .map(|command| ShellHistoryEntry {
                command: command.text,
                source,
            })
            .collect()
    }
}

#[cfg(test)]
fn parse_bash_history(
    raw: &[u8],
    marker: u8,
    format: BashHistoryFormat,
) -> Vec<String> {
    let mut commands = Vec::new();
    visit_bash_history(raw, marker, format, |command| {
        commands.push(command.to_owned())
    });
    commands
}

fn visit_bash_history(
    raw: &[u8],
    marker: u8,
    format: BashHistoryFormat,
    mut emit: impl FnMut(&str),
) {
    let mut context = bash::LineContext::default();
    let mut push = |record: &[u8]| {
        if let Ok(command) = std::str::from_utf8(record) {
            emit_history_command(&mut emit, command);
        }
    };
    let mut seen_timestamp = false;
    let mut record = Vec::new();
    let mut record_lines = 0;
    let mut complete_line = false;
    for line in raw.split_inclusive(|&byte| byte == b'\n') {
        let timestamp = if format == BashHistoryFormat::Lines && !seen_timestamp {
            is_bash_timestamp(line, marker, format)
        } else {
            context.timestamp(line, marker, format)
        };
        complete_line = line.ends_with(b"\n");
        if timestamp {
            push(&record);
            record.clear();
            record_lines = 0;
            seen_timestamp = true;
        } else if seen_timestamp {
            if record_lines != 0 {
                record.push(b'\n');
            }
            record.extend_from_slice(strip_line_ending(line));
            record_lines += 1;
        } else if format == BashHistoryFormat::Lines && complete_line {
            push(strip_line_ending(line));
        }
    }
    // The final newline can land before the rest of a multiline command.
    if record_lines == 1
        && complete_line
        && format != BashHistoryFormat::Unframed
        && context.tail_is_complete()
    {
        push(&record);
    }
}

fn complete_history_lines(raw: &str) -> impl Iterator<Item = &str> {
    // A file read during an append can end before the writer's newline.
    raw.split_inclusive('\n')
        .map_while(|line| line.strip_suffix('\n'))
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

#[cfg(test)]
fn parse_zsh_history(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    visit_zsh_history(raw, |command| out.push(command.to_owned()));
    out
}

fn visit_zsh_history(
    raw: &str,
    mut emit: impl FnMut(&str),
) {
    let mut command = String::new();
    for line in complete_history_lines(raw) {
        let line = if command.is_empty() {
            zsh_command_start(line)
        } else {
            line
        };
        if let Some(part) = line.strip_suffix('\\') {
            command.push_str(part);
            command.push('\n');
        } else {
            // Zsh adds a space after a final backslash so it cannot look
            // like a continuation. Its reader removes exactly that space.
            let line = line
                .strip_suffix(' ')
                .filter(|line| line.trim_end_matches(' ').ends_with('\\'))
                .unwrap_or(line);
            command.push_str(line);
            emit_history_command(&mut emit, &command);
            command.clear();
        }
    }
}

fn zsh_command_start(line: &str) -> &str {
    if line.starts_with("\\:") {
        return &line[1..];
    }
    line.strip_prefix(": ")
        .and_then(|line| {
            let (fields, command) = line.split_once(';')?;
            let (start, elapsed) = fields.split_once(':')?;
            start.parse::<i64>().ok()?;
            elapsed.parse::<i64>().ok()?;
            Some(command)
        })
        .unwrap_or(line)
}

#[cfg(test)]
fn parse_powershell_history(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    visit_powershell_history(raw, |command| out.push(command.to_owned()));
    out
}

fn visit_powershell_history(
    raw: &str,
    mut emit: impl FnMut(&str),
) {
    let mut command = String::new();
    for line in complete_history_lines(raw) {
        // PSReadLine adds exactly one marker before each embedded newline,
        // even if the command already ends that line with a backtick.
        if let Some(part) = line.strip_suffix('`') {
            command.push_str(part);
            command.push('\n');
        } else {
            command.push_str(line);
            emit_history_command(&mut emit, &command);
            command.clear();
        }
    }
}

#[cfg(test)]
fn parse_null_or_line_separated_history(raw: &[u8]) -> Vec<String> {
    provider_records(raw).flatten().map(str::to_owned).collect()
}

fn provider_records(raw: &[u8]) -> impl Iterator<Item = Option<&str>> {
    let delimiter = if raw.contains(&0) { 0 } else { b'\n' };
    raw.split_inclusive(move |&byte| byte == delimiter)
        .map(move |record| {
            if delimiter == b'\n' {
                strip_line_ending(record)
            } else {
                record.strip_suffix(b"\0").unwrap_or(record)
            }
        })
        .map(|record| {
            str::from_utf8(record)
                .ok()
                .filter(|command| !command.trim().is_empty())
        })
}

fn is_bash_timestamp(
    line: &[u8],
    marker: u8,
    format: BashHistoryFormat,
) -> bool {
    line.ends_with(b"\n")
        && strip_line_ending(line)
            .strip_prefix(&[marker])
            .is_some_and(|timestamp| {
                !timestamp.is_empty()
                    && timestamp.iter().all(u8::is_ascii_digit)
                    // Unframed files can contain numeric lines in command text.
                    // Look for the unpadded Unix seconds Bash could have written
                    // since it added timestamp support, rather than any number.
                    && (format != BashHistoryFormat::Unframed
                        || ((10..=19).contains(&timestamp.len()) && timestamp[0] != b'0'))
            })
}

fn emit_history_command(
    emit: &mut impl FnMut(&str),
    command: &str,
) {
    if command.contains('\0') {
        log::debug!("Skipping shell history record that cannot be represented as shell text");
        return;
    }
    if !command.trim().is_empty() {
        emit(command);
    }
}

#[derive(Debug)]
struct CommandOutput {
    stdout: Vec<u8>,
}

fn run_command<I, S>(
    context: ShellHistoryContext<'_>,
    command: impl AsRef<OsStr>,
    args: I,
    timeout: Duration,
) -> Result<CommandOutput, ShellHistoryError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let program = Path::new(command.as_ref());
    let command_name = program.to_string_lossy().into_owned();
    let program = if program.is_absolute() {
        program.to_owned()
    } else if program
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        context
            .resolve(program)
            .ok_or_else(|| ShellHistoryError::Command(io::ErrorKind::NotFound.into()))?
    } else if context.environment.is_some() {
        context
            .find_on_path(&command_name)
            .ok_or_else(|| ShellHistoryError::Command(io::ErrorKind::NotFound.into()))?
    } else {
        program.to_owned()
    };
    let mut command = Command::new(&program);
    if let Some(environment) = context.environment {
        command
            .env_clear()
            .envs(environment.iter().map(|(k, v)| (k, v)));
    }
    let cwd = context.working_directory();
    if let Some(cwd) = &cwd {
        command.current_dir(cwd);
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match command.spawn() {
        Err(error)
            if program.is_absolute()
                && matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                )
                && cwd.is_some_and(|cwd| !cwd.is_dir()) =>
        {
            // A provider can still read its history after the saved cwd has
            // disappeared. Keep its executable and session environment.
            let fallback = context
                .home_directory()
                .filter(|home| home.is_dir())
                .or_else(|| env::current_dir().ok())
                .ok_or(ShellHistoryError::Command(error))?;
            command.current_dir(fallback).spawn()
        }
        result => result,
    }
    .map_err(ShellHistoryError::Command)?;

    let stdout = child.stdout.take().expect("child stdout is piped");
    let result = wait_for_command(&mut child, command_name, timeout, stdout);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn wait_for_command(
    child: &mut std::process::Child,
    command_name: String,
    timeout: Duration,
    mut stdout: std::process::ChildStdout,
) -> Result<CommandOutput, ShellHistoryError> {
    let started = Instant::now();
    let timed_out = || ShellHistoryError::CommandTimedOut(command_name.clone());
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use rustix::fs::fcntl_getfl;
        use rustix::fs::fcntl_setfl;
        let flags =
            fcntl_getfl(&stdout).map_err(|error| ShellHistoryError::Command(error.into()))?;
        fcntl_setfl(&stdout, flags | OFlags::NONBLOCK)
            .map_err(|error| ShellHistoryError::Command(error.into()))?;
    }
    let mut bytes = Vec::new();
    let mut buf = [0; 16 * 1024];
    let mut eof = false;
    loop {
        let status = child.try_wait().map_err(ShellHistoryError::Command)?;
        if status.is_some_and(|status| !status.success()) {
            return Err(ShellHistoryError::CommandFailed(command_name));
        }
        if eof && status.is_some() {
            return Ok(CommandOutput { stdout: bytes });
        }
        let remaining = timeout
            .checked_sub(started.elapsed())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(timed_out)?;
        if !eof {
            match read_provider_stdout(&mut stdout, &mut buf) {
                Ok(0) => eof = true,
                Ok(n) if bytes.len() as u64 + n as u64 <= MAX_HISTORY_BYTES => {
                    bytes.extend_from_slice(&buf[..n]);
                    continue;
                }
                Ok(_) => {
                    return Err(ShellHistoryError::Command(io::Error::other(
                        "shell history output exceeds the size limit",
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(ShellHistoryError::Command(error)),
            }
        }
        thread::sleep(CHILD_POLL_INTERVAL.min(remaining));
    }
}

#[cfg(unix)]
fn read_provider_stdout(
    stdout: &mut std::process::ChildStdout,
    buf: &mut [u8],
) -> io::Result<usize> {
    stdout.read(buf)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn read_provider_stdout(
    stdout: &mut std::process::ChildStdout,
    buf: &mut [u8],
) -> io::Result<usize> {
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null_mut;

    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    let mut available = 0;
    // SAFETY: stdout owns the pipe handle and available is a valid output
    // pointer.
    let ok = unsafe {
        PeekNamedPipe(
            stdout.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        )
    };
    if ok == 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::BrokenPipe {
            Ok(0)
        } else {
            Err(error)
        };
    }
    if available == 0 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    // This caller is the pipe's sole reader, so these bytes cannot be consumed
    // elsewhere.
    let len = buf.len().min(available as usize);
    stdout.read(&mut buf[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_history_preserves_framed_records_but_omits_ambiguous_multiline_tails() {
        let stamped = b"plain\n#1710000000\nfirst\nsecond\n#1710000001\nthird\n";
        let mixed = [stamped.as_slice(), b"plain tail one\nplain tail two\n"].concat();
        for (format, single_line_tail, multiline_tail) in [
            (
                BashHistoryFormat::Lines,
                &["plain", "first\nsecond", "third"][..],
                &["plain", "first\nsecond"][..],
            ),
            (
                BashHistoryFormat::Timestamped,
                &["first\nsecond", "third"][..],
                &["first\nsecond"][..],
            ),
            (
                BashHistoryFormat::Unframed,
                &["first\nsecond"][..],
                &["first\nsecond"][..],
            ),
        ] {
            assert_eq!(parse_bash_history(stamped, b'#', format), single_line_tail);
            assert_eq!(parse_bash_history(&mixed, b'#', format), multiline_tail);
        }
    }

    #[test]
    fn bash_line_mode_imports_unstamped_lines() {
        assert_eq!(
            parse_bash_history(b"plain one\nplain two\n", b'#', BashHistoryFormat::Lines),
            ["plain one", "plain two"]
        );
    }

    #[test]
    fn unframed_bash_history_does_not_offer_physical_lines() {
        let raw = b"echo old\ncat <<'EOF'\necho quoted text\nEOF\n\
                    if true; then\n  echo indented\nfi\nprintf 'one\necho quoted again\nlast'\n";
        assert!(parse_bash_history(raw, b'#', BashHistoryFormat::Unframed).is_empty());
        assert!(parse_bash_history(raw, b'#', BashHistoryFormat::Timestamped).is_empty());
        assert_eq!(
            parse_bash_history(
                b"echo unframed prefix\r\n;1700000000\r\nprintf 'one\r\ntwo'\r\n\
                  ;1700000001\r\necho final\r\n",
                b';',
                BashHistoryFormat::Unframed,
            ),
            ["printf 'one\ntwo'"]
        );
    }

    #[test]
    fn bash_numeric_comments_inside_compound_commands_are_not_timestamps() {
        let body = "#1700000000\necho skipped\n#1700000001";
        for (start, end) in [
            ("if false; then", "fi"),
            ("if false; then if true; then", "fi; fi"),
            ("time -p if false; then", "fi"),
            ("coproc child if false; then", "fi"),
            ("while false; do", "done"),
            ("while { false; }; do", "done"),
            ("for x in a b; do", "done"),
            ("for x in a b; do { :; }", "done"),
            ("for x in a b; {", "}"),
            ("for x\n{", "}"),
            ("for ((x=0;x<1;x++)) {", "}"),
            ("select x in a b; {", "}"),
            ("for x in a b; { for y in c d; {", "}; }"),
            ("for ((x=0;x<1;x++)) do if false; then", "fi; done"),
            ("case x in\n y)", ";;\nesac"),
            ("(", ")"),
            ("{", "}"),
            ("save() {", "}"),
            ("function save\n{", "}"),
            ("function save () {", "}"),
            ("cat <(case x in\n y)", ";;\nesac)"),
        ] {
            let command = format!("{start}\n{body}\n{end}");
            let next = "#1700000002\necho next\n#1700000003\necho last\n";
            let raw = format!("{command}\n{next}");
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Unframed),
                ["echo next"],
                "{command}"
            );
            let stamped = format!("#1699999999\n{raw}");
            for format in [BashHistoryFormat::Timestamped, BashHistoryFormat::Lines] {
                assert_eq!(
                    parse_bash_history(stamped.as_bytes(), b'#', format),
                    [command.as_str(), "echo next", "echo last"]
                );
            }
        }
    }

    #[test]
    fn bash_redirections_do_not_treat_operands_as_reserved_words() {
        for command in [
            "> if printf hello",
            "<while printf hello",
            "> file if printf hello",
            "printf hello | >| case cat",
            "2>> for printf hello",
            "&>> until printf hello",
            "<<< select cat",
            "3<&0 <> if printf hello",
            "> \\\nif printf hello",
            "> 'multi\nline' if printf hello",
            "> \"$(\n#1700000000\nprintf if\n)\" printf hello",
        ] {
            let raw =
                format!("#1699999999\n{command}\n#1700000001\necho next\n#1700000002\necho last\n");
            for format in [BashHistoryFormat::Timestamped, BashHistoryFormat::Lines] {
                assert_eq!(
                    parse_bash_history(raw.as_bytes(), b'#', format),
                    [command, "echo next", "echo last"],
                    "{command}"
                );
            }
        }
    }

    #[test]
    fn bash_numeric_heredoc_payload_lines_are_not_timestamps() {
        for heredoc in [
            "cat <<'EOF'\n#123\necho example\n#456\nEOF",
            "cat <<'EOF'\n#1700000000\necho example\n#1700000001\nEOF",
            "cat <<$'EOF'\n#1700000000\necho example\n#1700000001\nEOF",
            "cat <<$\"EOF\"\n$EOF\n#1700000000\necho payload\n#1700000001\nEOF",
            "cat <<-$'\\x45\\117'\"F\"\n\t#1700000000\necho example\n#1700000001\n\tEOF",
            "cat <<$'EO\\u0046'\ncontinued\\\nEOF",
            "cat <<$'EOF\\0ignored'X\n#1700000000\necho example\n#1700000001\nEOFX",
            "cat <<-\"EO\"F\n\t#1700000000\n#1700000000\necho example\n#1700000001\n\tEOF",
            "cat <<\\A <<'B'\n#1700000000\nA\n#1700000001\necho example\n#1700000002\nB",
            "cat <<EOF\ncontinued\\\nEOF\n#1700000000\necho example\n#1700000001\nEO\\\nF",
        ] {
            let raw = format!("{heredoc}\n");
            let mixed =
                format!("#1700000000\necho earlier\n#1700000001\n{raw}#1700000002\necho final\n");
            for (format, expected) in [
                (BashHistoryFormat::Unframed, vec!["echo earlier", heredoc]),
                (
                    BashHistoryFormat::Timestamped,
                    vec!["echo earlier", heredoc, "echo final"],
                ),
            ] {
                assert!(parse_bash_history(raw.as_bytes(), b'#', format).is_empty());
                assert_eq!(parse_bash_history(mixed.as_bytes(), b'#', format), expected);
            }
        }
        let mixed = b"cat <<EOF\n#1700000000\necho payload\n#1700000001\nEOF\n\
                      #1700000002\necho real\n#1700000003\necho last\n";
        assert_eq!(
            parse_bash_history(mixed, b'#', BashHistoryFormat::Unframed),
            ["echo real"]
        );
        assert_eq!(
            parse_bash_history(
                b"#123\necho earlier\n#456\necho final\n",
                b'#',
                BashHistoryFormat::Timestamped,
            ),
            ["echo earlier", "echo final"]
        );
    }

    #[test]
    fn bash_numeric_lines_inside_command_substitutions_are_not_timestamps() {
        for command in [
            r#"printf '%s\n' "$(printf '%s' "first
#1700000000
echo payload
#1700000001
last")""#,
            r#"printf '%s\n' "$(printf '%s' "$(printf '%s' 'first
#1700000000
echo payload
#1700000001
last')")""#,
            r#"printf '%s\n' "$( (cat <<$'EOF'
#1700000000
echo payload
#1700000001
EOF
); printf '%s' "last")""#,
            "printf '%s\\n' $(\n#1700000000\necho payload\n#1700000001\n)",
        ] {
            let raw =
                format!("#1700000002\n{command}\n#1700000003\necho next\n#1700000004\necho last\n");
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Timestamped),
                [command, "echo next", "echo last"]
            );
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Unframed),
                [command, "echo next"]
            );
        }
    }

    #[test]
    fn bash_arithmetic_substitutions_preserve_history_boundaries() {
        for command in [
            "echo $(( $(grep -c '(' file) + 1 ))",
            r#"echo "$(( $(: ")"; printf 1) + 1 ))""#,
            r#"echo "${x:-$(( $(: ')'; printf 1) + 1 ))}""#,
            "(( x = $(: '('; printf 1) + 1 ))",
            "echo $(( $(( 1 + $(\n#1700000000\n: '('; printf 1\n) )) + 1 ))",
            "printf '%s' $((1))#suffix |\n#1700000000\ncat",
        ] {
            let raw =
                format!("#1700000002\n{command}\n#1700000003\necho next\n#1700000004\necho last\n");
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Timestamped),
                [command, "echo next", "echo last"]
            );
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Unframed),
                [command, "echo next"]
            );
        }
    }

    #[test]
    fn bash_array_subscripts_do_not_start_heredocs() {
        for command in [
            "arr[1<<2]=foo",
            "a[0]=one b[1<<2]=two",
            "a='one two' b[0]=two c[1<<2]+=three",
            "a+=(one) b=() c[1<<2]=two",
            "arr[other[1<<2]]=foo",
            "arr[1 + $(\n#1700000000\nprintf 1\n) << 2]=foo",
            "arr[1<<2]=foo cat <<EOF\n#1700000000\nEOF",
            "echo arr[1<<EOF\n#1700000000\nEOF",
            "a[0]=one echo arr[1<<EOF\n#1700000000\nEOF",
            "a[1<<2] b[1<<EOF\n#1700000000\nEOF",
        ] {
            let raw = format!("#1700000001\n{command}\n#1700000002\necho next\n");
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Timestamped),
                [command, "echo next"],
                "{command}"
            );
        }
    }

    #[test]
    fn bash_numeric_lines_inside_parameter_expansions_are_not_timestamps() {
        for command in [
            r#"printf '%s\n' "${x:-"first
#1700000000
echo payload
#1700000001
last"}""#,
            r#"printf '%s\n' "${x:-${y:-"first}
#1700000000
echo payload
#1700000001
last"}}""#,
            r#"printf '%s\n' "${x:-first
#1700000000
echo payload
#1700000001
last}""#,
            r#"printf '%s\n' "${x:-$(printf '%s' "first
#1700000000
echo payload
#1700000001
last")}""#,
        ] {
            let raw =
                format!("#1700000002\n{command}\n#1700000003\necho next\n#1700000004\necho last\n");
            for format in [BashHistoryFormat::Lines, BashHistoryFormat::Timestamped] {
                assert_eq!(
                    parse_bash_history(raw.as_bytes(), b'#', format),
                    [command, "echo next", "echo last"]
                );
            }
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Unframed),
                [command, "echo next"]
            );
        }
    }

    #[test]
    fn bash_history_skips_lexically_incomplete_stamped_tails() {
        for format in [BashHistoryFormat::Timestamped, BashHistoryFormat::Lines] {
            for incomplete in [
                "cat <<EOF",
                "cat <<$'EOF'",
                "cat <<",
                "printf 'first",
                "printf \"first",
                "printf '%s' \"$(echo first",
                r#"printf '%s' "${x:-"first""#,
                "echo first\\",
                "echo value |",
                "echo value |& \t",
                "echo value | # more to come",
                "echo value ||",
                "echo one &&",
                "echo one && \t# more to come",
            ] {
                let raw = format!("#1710000000\necho earlier\n#1710000001\n{incomplete}\n");
                assert_eq!(
                    parse_bash_history(raw.as_bytes(), b'#', format),
                    ["echo earlier"],
                    "{incomplete}"
                );
            }
            for complete in [
                r#"printf '%s' "$(printf '%s' "first")""#,
                r#"printf '%s' "${x:-"first"}""#,
                r#"printf '%s' "$${""#,
                r"printf '%s' '$('",
                r"echo \$\(first",
                "echo $((1 << 3))",
                "echo ok # cat <<EOF",
                "cat <<<EOF",
                "echo value | cat",
                "echo value |& cat",
                "echo value >| file",
                "echo value # |",
                "echo 'value |'",
                "echo if then fi",
                "'if' false",
                "items=(if then fi)",
                "items=()",
                "[[ a == a ]] && ((1+1))",
                "echo one &",
                "echo one && echo two",
                "echo 'one &&'",
                "echo one >&2",
                r"echo value \|",
            ] {
                let raw = format!("#1710000000\necho earlier\n#1710000001\n{complete}\n");
                assert_eq!(
                    parse_bash_history(raw.as_bytes(), b'#', format),
                    ["echo earlier", complete]
                );
            }
            assert_eq!(
                parse_bash_history(
                    b"#1710000000\necho value |\ncat\n#1710000001\necho final\n",
                    b'#',
                    format,
                ),
                ["echo value |\ncat", "echo final"]
            );
            assert_eq!(
                parse_bash_history(
                    b"#1700000000\necho one &&\n#1700000001\necho two\n\
                      #1700000002\necho final\n",
                    b'#',
                    format,
                ),
                ["echo one &&\n#1700000001\necho two", "echo final"]
            );
        }
    }

    #[test]
    fn bash_numeric_ansi_c_quote_lines_are_not_timestamps() {
        let ansi_c = r"printf $'it\'s
#1700000000
echo payload
#1700000001
last'";
        let single = r"printf 'literal\'";
        let raw =
            format!("#1700000002\n{ansi_c}\n#1700000003\n{single}\n#1700000004\necho final\n");
        assert_eq!(
            parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Timestamped),
            [ansi_c, single, "echo final"]
        );
        assert_eq!(
            parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Unframed),
            [ansi_c, single]
        );
    }

    #[test]
    fn bash_history_does_not_treat_a_partial_line_as_a_record_boundary() {
        for format in [
            BashHistoryFormat::Lines,
            BashHistoryFormat::Timestamped,
            BashHistoryFormat::Unframed,
        ] {
            assert!(parse_bash_history(b"#1710000000\nprintf 'one\ntw", b'#', format).is_empty());
            assert!(parse_bash_history(b"#1710000000\necho partial", b'#', format).is_empty());
            assert!(
                parse_bash_history(b"#1710000000\nprintf 'one\ntwo'\n#1710000001", b'#', format)
                    .is_empty()
            );
        }
        assert_eq!(
            parse_bash_history(b"echo complete\necho par", b'#', BashHistoryFormat::Lines),
            ["echo complete"]
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_history_import_after_unsetting_histtimeformat() {
        let path = env::temp_dir().join(format!("term41-bash-written-{}", std::process::id()));
        let script = r#"
            {
                unset HISTFILE HISTCONTROL HISTIGNORE HISTTIMEFORMAT
                HISTSIZE=100
                HISTFILESIZE=100
                set -o history
                history -c
                shopt -s cmdhist lithist
                histchars="!^$2"
                history -s $'printf "one\necho quoted prefix\ntwo"'
                history -a "$1" || exit
                HISTTIMEFORMAT='%s '
                history -s $'printf "%s\\n" "first\nsecond"'
                history -s 'echo last stamped'
                history -a "$1" || exit
                unset HISTTIMEFORMAT
                history -s $'printf "one\necho quoted tail\ntwo"'
                history -a "$1"
            }
        "#;
        for marker in *b"#;" {
            let output = Command::new("bash")
                .args(["--noprofile", "--norc", "-c", script, "bash"])
                .arg(&path)
                .arg(char::from(marker).to_string())
                .env_remove("BASH_ENV")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            for format in [BashHistoryFormat::Unframed, BashHistoryFormat::Timestamped] {
                let commands = load_history_file(
                    &path,
                    ShellHistorySource::Bash,
                    &ShellHistoryOptions {
                        bash_history_format: format,
                        bash_timestamp_marker: marker,
                        ..Default::default()
                    },
                )
                .unwrap();
                assert_eq!(
                    commands
                        .into_iter()
                        .map(|entry| entry.command)
                        .collect::<Vec<_>>(),
                    ["printf \"%s\\n\" \"first\nsecond\""]
                );
            }
            fs::remove_file(&path).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_written_unframed_multiline_commands_do_not_add_history_entries() {
        let path = env::temp_dir().join(format!("term41-bash-heredoc-{}", std::process::id()));
        let script = r#"
            {
                unset HISTFILE HISTCONTROL HISTIGNORE
                HISTSIZE=100
                set -o history
                history -c
                shopt -s cmdhist lithist
                histchars='!^#'
                HISTTIMEFORMAT='%s '
                history -s $'printf "first\nsecond"'
                history -s 'echo last timestamped'
                history -a "$1" || exit
                unset HISTTIMEFORMAT
                history -s "$2"
                history -a "$1"
            }
        "#;
        for command in [
            "cat <<EOF\n#1700000000\necho example\n#1700000001\nEOF",
            "if false; then\n#1700000000\necho skipped\n#1700000001\nfi",
        ] {
            let output = Command::new("bash")
                .args(["--noprofile", "--norc", "-c", script, "bash"])
                .arg(&path)
                .arg(command)
                .env_remove("BASH_ENV")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let raw = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            assert!(raw.ends_with(format!("{command}\n").as_bytes()));
            assert_eq!(
                parse_bash_history(&raw, b'#', BashHistoryFormat::Unframed),
                ["printf \"first\nsecond\""]
            );
        }
    }

    #[test]
    fn parses_bash_history_with_optional_timestamps() {
        assert_eq!(
            parse_bash_history(
                b"cargo check\n#1710000000\ncargo test\n",
                b'#',
                BashHistoryFormat::Lines
            ),
            ["cargo check", "cargo test"]
        );
    }

    #[test]
    fn timestamps_delimit_multiline_bash_entries() {
        assert_eq!(
            parse_bash_history(
                b"old\n#1710000000\nfor x in a b; do\n\n  echo \
                  \"$x\"\ndone\n#1710000001\nnext\n#1710000002\n",
                b'#',
                BashHistoryFormat::Lines,
            ),
            ["old", "for x in a b; do\n\n  echo \"$x\"\ndone", "next"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn command_stdout_can_exceed_pipe_capacity() {
        let output = run_command(
            ShellHistoryContext::default(),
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
        let error = run_command(
            ShellHistoryContext::default(),
            "sleep",
            ["5"],
            Duration::from_millis(30),
        )
        .unwrap_err();
        assert!(matches!(error, ShellHistoryError::CommandTimedOut(_)));
    }

    #[cfg(unix)]
    #[test]
    fn command_timeout_also_applies_to_stdout_after_child_exits() {
        let mut child = Command::new("sh")
            .args(["-c", "(sleep 1) & exit 0"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        assert!(child.wait().unwrap().success());
        let error = wait_for_command(
            &mut child,
            "sh".to_owned(),
            Duration::from_millis(50),
            stdout,
        )
        .unwrap_err();
        assert!(matches!(error, ShellHistoryError::CommandTimedOut(_)));
    }

    #[test]
    fn parses_zsh_extended_and_plain_history() {
        assert_eq!(
            parse_zsh_history(
                ": 1710000000:0;cargo check\ncargo test\n: not a timestamp; echo plain\n: \
                 1710000000:; echo missing\n: 1710000000:bad; echo invalid\n\\: 1710000000:0;echo \
                 escaped\n: -1:-2;echo signed\n"
            ),
            [
                "cargo check",
                "cargo test",
                ": not a timestamp; echo plain",
                ": 1710000000:; echo missing",
                ": 1710000000:bad; echo invalid",
                ": 1710000000:0;echo escaped",
                "echo signed",
            ]
        );
    }

    #[test]
    fn zsh_recovers_after_a_dangling_meta_escape() {
        for newline in [b"\n".as_slice(), b"\r\n"] {
            let raw = [
                b"before\nbad \x83",
                newline,
                b": 1710000000:0;print caf\xc3\xa9 \xf0\x83\xbf\x83\xac\xbf\n\
                  bad multiline\\\nlast \x83",
                newline,
                b"after\nincomplete \x83",
            ]
            .concat();
            assert_eq!(
                parse_zsh_history(&mark_invalid_history_bytes(&decode_zsh_metafied(&raw))),
                ["before", "print caf\u{e9} \u{1f33f}", "after"]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Zsh on PATH; run the shell integration tests explicitly"]
    fn imports_zsh_written_plain_and_extended_history() {
        let path = env::temp_dir().join(format!("term41-zsh-written-{}", std::process::id()));
        let script = r#"
            HISTSIZE=100
            SAVEHIST=100
            unsetopt EXTENDED_HISTORY
            print -s -- ': not a timestamp; echo plain'
            fc -W "$1" || exit
            setopt EXTENDED_HISTORY
            print -s -- $'print caf\xc3\xa9 \xf0\x9f\x8c\xbf'
            fc -AI "$1"
        "#;
        let output = Command::new("zsh")
            .args(["-f", "-i", "-c", script, "zsh"])
            .arg(&path)
            .env("LC_ALL", "C")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let history = load_history_file(
            &path,
            ShellHistorySource::Zsh,
            &ShellHistoryOptions::default(),
        );
        fs::remove_file(path).unwrap();
        assert_eq!(
            history
                .unwrap()
                .into_iter()
                .map(|entry| entry.command)
                .collect::<Vec<_>>(),
            [": not a timestamp; echo plain", "print caf\u{e9} \u{1f33f}"]
        );
    }

    #[test]
    fn git_bash_loads_histfile_when_atuin_is_disabled() {
        let history =
            std::env::temp_dir().join(format!("term41-git-bash-{}.history", std::process::id()));
        std::fs::write(&history, "#1700000000\ncargo check\n#1700000001\n").unwrap();
        let environment = [
            ("SHELL".into(), "C:/Program Files/Git/bin/bash.exe".into()),
            ("HISTFILE".into(), history.clone().into_os_string()),
        ];
        let result = load_shell_history(
            ShellHistoryContext {
                environment: Some(&environment),
                cwd: None,
            },
            &ShellHistoryOptions {
                prefer_atuin: false,
                ..Default::default()
            },
        );
        std::fs::remove_file(history).unwrap();
        let entries = result.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].command, "cargo check");
    }

    #[test]
    fn zsh_fc_fixture_preserves_multiline_entries() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/zsh-fc.history");
        let environment = [
            ("SHELL".into(), "zsh".into()),
            ("HISTFILE".into(), fixture.into_os_string()),
        ];
        let entries = load_shell_history(
            ShellHistoryContext {
                environment: Some(&environment),
                cwd: None,
            },
            &ShellHistoryOptions::default(),
        )
        .unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.command.as_str())
                .collect::<Vec<_>>(),
            [
                "if true; then\n  print hello\nfi",
                "print one \\\n two\n\n three",
                "next"
            ]
        );
    }

    #[test]
    fn capped_zsh_history_skips_the_first_partial_command() {
        let raw = b"abbreviated\\\n: not a header;\\\nlast line\nnext\n";
        for cutoff in 1..=raw.len() - b"next\n".len() {
            let read_from = cutoff.saturating_sub(3);
            let tail = &raw[read_from..];
            let start = complete_history_start(tail, cutoff - read_from, Some(b'\\'));
            assert_eq!(&tail[start..], b"next\n", "cutoff {cutoff}");
        }
    }

    #[test]
    fn zsh_final_backslash_keeps_only_the_original_spaces() {
        let raw = concat!(
            ": 1796692806:0;echo final \\\x20\n",
            ": 1796692806:0;echo literal \\\x20\x20\x20\n",
            ": 1796692806:0;next\n",
        );
        assert_eq!(
            parse_zsh_history(raw),
            ["echo final \\", "echo literal \\  ", "next"]
        );
    }

    #[test]
    fn zsh_imports_appended_records_only_after_the_final_newline() {
        let first = "prior\n";
        for (record, command) in [
            ("echo next\n", "echo next"),
            (
                ": 1710000000:0;print one \\\\\n two\\\n\n",
                "print one \\\n two\n",
            ),
            (": 1710000000:0;echo final \\ \n", "echo final \\"),
        ] {
            for end in 0..record.len() {
                let raw = format!("{first}{}", &record[..end]);
                assert_eq!(parse_zsh_history(&raw), ["prior"], "{raw:?}");
            }
            assert_eq!(
                parse_zsh_history(&format!("{first}{record}")),
                ["prior", command]
            );
        }
    }

    #[test]
    fn parses_powershell_psreadline_history() {
        assert_eq!(
            parse_powershell_history("Get-ChildItem\r\ncargo test  \r\n\n"),
            ["Get-ChildItem", "cargo test  "]
        );
        for newline in ["\n", "\r\n"] {
            let raw = ["Get-Date`", "Get-Location", "echo next` ", "unfinished`"].join(newline);
            assert_eq!(
                parse_powershell_history(&raw),
                ["Get-Date\nGet-Location", "echo next` "]
            );
        }
    }

    #[test]
    fn powershell_imports_appended_records_only_after_the_final_newline() {
        for newline in ["\n", "\r\n"] {
            // WriteLine uses the platform newline, but embedded newlines are
            // LF.
            let first = format!("prior{newline}");
            for (body, command) in [
                ("Get-Date", "Get-Date"),
                ("Get-Date``\nGet-Location", "Get-Date`\nGet-Location"),
            ] {
                let record = format!("{body}{newline}");
                for end in 0..record.len() {
                    let raw = format!("{first}{}", &record[..end]);
                    assert_eq!(parse_powershell_history(&raw), ["prior"], "{raw:?}");
                }
                assert_eq!(
                    parse_powershell_history(&format!("{first}{record}")),
                    ["prior", command]
                );
            }
        }
    }

    #[test]
    fn powershell_skips_a_damaged_record_including_its_continuations() {
        let raw = b"before\r\nbad \xff`\r\ncontinuation`\r\nlast\r\nafter \xef\xbf\xbd\r\n";
        assert_eq!(
            parse_powershell_history(&mark_invalid_history_bytes(raw)),
            ["before", "after \u{fffd}"]
        );
    }

    #[test]
    fn capped_powershell_history_skips_every_partial_record_boundary() {
        for newline in ["\n", "\r\n"] {
            let first = ["Get-Date``", "Get-Location", ""].join(newline);
            let next = format!("next{newline}");
            let raw = format!("{first}{next}");
            assert_eq!(
                parse_powershell_history(&raw),
                ["Get-Date`\nGet-Location", "next"]
            );
            // Include a cutoff exactly at the start of the continuation,
            // where the marker and the newline are both before the cutoff.
            for cutoff in 1..=first.len() {
                let read_from = cutoff.saturating_sub(3);
                let tail = &raw.as_bytes()[read_from..];
                let start = complete_history_start(tail, cutoff - read_from, Some(b'`'));
                assert_eq!(&tail[start..], next.as_bytes(), "cutoff {cutoff}");
            }
        }
    }

    #[test]
    fn bash_history_keeps_recent_order_after_compacting_duplicates_with_a_large_survivor() {
        let path = env::temp_dir().join(format!("term41-history-survivor-{}", std::process::id()));
        let large = "l".repeat(2 * 1024 * 1024);
        let mut raw = format!("old\n{large}\na\nb\nc\n");
        raw.push_str(&"x\n".repeat(32 * 1024));
        raw.push_str("b\n");
        fs::write(&path, raw).unwrap();
        let result = load_history_file(
            &path,
            ShellHistorySource::Bash,
            &ShellHistoryOptions {
                max_entries: 5,
                bash_history_format: BashHistoryFormat::Lines,
                ..Default::default()
            },
        );
        fs::remove_file(path).unwrap();
        let entries = result.unwrap();
        let commands: Vec<_> = entries.iter().map(|entry| entry.command.as_str()).collect();
        assert_eq!(commands, [large.as_str(), "a", "c", "x", "b"]);
    }

    #[test]
    fn capped_history_drops_multiline_fragments_but_keeps_plain_bash_lines() {
        let path = env::temp_dir().join(format!("term41-history-tail-{}", std::process::id()));
        for (provider, head, tail, expected) in [
            (
                ShellHistorySource::Bash,
                "#1700000000\nif ",
                "\nfi\n#1700000001\nnext\n",
                "#1700000001\nnext\n",
            ),
            (ShellHistorySource::Bash, "echo ", "\nnext\n", "next\n"),
            (
                ShellHistorySource::Bash,
                "echo ",
                "\nplain one\nplain two\n#1700000001\nnext\n",
                "plain one\nplain two\n#1700000001\nnext\n",
            ),
            (
                ShellHistorySource::Bash,
                "plain prefix\n#1700000000\nif ",
                "\nfi\n",
                "",
            ),
            (
                ShellHistorySource::PowerShell,
                "echo ",
                "`\r\n  continued`\r\nlast\r\nnext\r\n",
                "next\r\n",
            ),
        ] {
            let mut raw = String::from(head);
            raw.push_str(&"x".repeat(MAX_HISTORY_BYTES as usize));
            raw.push_str(tail);
            fs::write(&path, raw).unwrap();
            let options = ShellHistoryOptions {
                bash_history_format: BashHistoryFormat::Lines,
                ..Default::default()
            };
            assert_eq!(
                read_history_tail(&path, provider, &options).unwrap(),
                expected.as_bytes()
            );
        }
        let mut raw = "plain history\n".repeat(400);
        raw.push_str("#1700000000\nif ");
        raw.push_str(&"x".repeat(MAX_HISTORY_BYTES as usize));
        raw.push_str("\nlast line of the same record\n");
        fs::write(&path, raw).unwrap();
        assert!(
            load_history_file(
                &path,
                ShellHistorySource::Bash,
                &ShellHistoryOptions::default()
            )
            .unwrap()
            .is_empty()
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn capped_bash_history_recovers_lexical_context_before_accepting_timestamps() {
        let path = env::temp_dir().join(format!("term41-unframed-history-{}", std::process::id()));
        let commands = |format| {
            load_history_file(
                &path,
                ShellHistorySource::Bash,
                &ShellHistoryOptions {
                    bash_history_format: format,
                    ..Default::default()
                },
            )
            .unwrap()
            .into_iter()
            .map(|entry| entry.command)
            .collect::<Vec<_>>()
        };
        for (start, end) in [
            ("printf '%s\\n' '", "last'"),
            (r"printf $'it\'s", "last'"),
            ("cat <<'EOF'\n", "EOF"),
            ("cat <<$'EOF'\n", "EOF"),
            ("if false; then\n", "fi"),
            ("for x in a b; {\n", "}"),
            (r#"printf '%s\n' "$(printf '%s' "first"#, r#"last")""#),
            (r#"printf '%s\n' "${x:-"first"#, r#"last"}""#),
        ] {
            let mut raw = b"#1699999999\n".to_vec();
            raw.extend_from_slice(start.as_bytes());
            raw.extend(std::iter::repeat_n(b'x', MAX_HISTORY_BYTES as usize));
            raw.extend_from_slice(b"\n#1700000000\necho payload\n#1700000001\n");
            raw.extend_from_slice(end.as_bytes());
            raw.push(b'\n');
            fs::write(&path, &raw).unwrap();
            assert!(commands(BashHistoryFormat::Unframed).is_empty());
            assert!(commands(BashHistoryFormat::Timestamped).is_empty());
            assert!(commands(BashHistoryFormat::Lines).is_empty());

            raw.extend_from_slice(b"#1700000002\necho real\n#1700000003\necho last\n");
            fs::write(&path, raw).unwrap();
            assert_eq!(commands(BashHistoryFormat::Unframed), ["echo real"]);
            assert_eq!(
                commands(BashHistoryFormat::Timestamped),
                ["echo real", "echo last"]
            );
            assert_eq!(
                commands(BashHistoryFormat::Lines),
                ["echo real", "echo last"]
            );
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn capped_bash_history_does_not_recover_context_beyond_scan_limits() {
        let path =
            env::temp_dir().join(format!("term41-history-scan-limit-{}", std::process::id()));
        // A sparse prefix makes the first line exceed 8 MiB or puts the
        // first complete line of the tail beyond the 64 MiB prefix budget.
        for prefix_len in [2 * MAX_HISTORY_BYTES, MAX_BASH_PREFIX_SCAN_BYTES] {
            let mut file = fs::File::create(&path).unwrap();
            file.seek(SeekFrom::Start(prefix_len)).unwrap();
            io::Write::write_all(
                &mut file,
                b"\n#1700000000\necho real\n#1700000001\necho last\n",
            )
            .unwrap();
            drop(file);
            for format in [BashHistoryFormat::Unframed, BashHistoryFormat::Timestamped] {
                assert!(
                    read_history_tail(
                        &path,
                        ShellHistorySource::Bash,
                        &ShellHistoryOptions {
                            bash_history_format: format,
                            ..Default::default()
                        },
                    )
                    .unwrap()
                    .is_empty()
                );
            }
        }
        assert!(
            read_history_tail(
                &path,
                ShellHistorySource::Bash,
                &ShellHistoryOptions {
                    bash_history_format: BashHistoryFormat::Lines,
                    ..Default::default()
                },
            )
            .unwrap()
            .is_empty()
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn capped_bash_history_recovers_after_an_array_subscript_in_the_prefix() {
        let path = env::temp_dir().join(format!("term41-array-history-{}", std::process::id()));
        let mut raw = b"#1700000001\narr[1<<2]=foo\n#1700000002\n# ".to_vec();
        raw.extend(std::iter::repeat_n(b'x', MAX_HISTORY_BYTES as usize));
        raw.extend_from_slice(b"\n#1700000003\necho next\n#1700000004\necho last\n");
        fs::write(&path, raw).unwrap();
        let commands = load_history_file(
            &path,
            ShellHistorySource::Bash,
            &ShellHistoryOptions {
                bash_history_format: BashHistoryFormat::Timestamped,
                ..Default::default()
            },
        )
        .unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(
            commands
                .iter()
                .map(|entry| entry.command.as_str())
                .collect::<Vec<_>>(),
            ["echo next", "echo last"]
        );
    }

    #[test]
    fn custom_bash_timestamp_marker_applies_to_capped_and_uncapped_history() {
        let path =
            env::temp_dir().join(format!("term41-bash-custom-marker-{}", std::process::id()));
        let mut raw = b"\xC31700000000\r\n".to_vec();
        raw.extend(std::iter::repeat_n(b'x', MAX_HISTORY_BYTES as usize));
        raw.extend_from_slice(
            b"\r\nfragment\r\n\xC31700000001\r\nfirst\r\n#1700000002\r\nlast\r\n\
              \xC31700000003\r\n#1700000004\r\ndefault tail\r\n",
        );
        fs::write(&path, raw).unwrap();
        let commands = |options: &ShellHistoryOptions| {
            load_reported_shell_history(
                ShellHistoryContext {
                    environment: Some(&[]),
                    cwd: None,
                },
                options,
                Some((&path, ShellHistorySource::Bash)),
            )
            .unwrap()
            .into_iter()
            .map(|entry| entry.command)
            .collect::<Vec<_>>()
        };
        let default = ShellHistoryOptions {
            bash_history_format: BashHistoryFormat::Timestamped,
            ..Default::default()
        };
        let mut custom = ShellHistoryOptions {
            bash_timestamp_marker: 0xC3,
            ..default.clone()
        };
        for _ in 0..2 {
            assert_eq!(commands(&default), ["default tail"]);
            assert_eq!(commands(&custom), ["first\n#1700000002\nlast"]);
        }
        custom.bash_history_format = BashHistoryFormat::Unframed;
        assert_eq!(commands(&custom), ["first\n#1700000002\nlast"]);

        fs::write(
            &path,
            b"plain\r\n;1700000000\r\nfirst\r\n;not a timestamp\r\nlast\r\n;1700000001\r\nfinal\r\n",
        )
        .unwrap();
        custom.bash_timestamp_marker = b';';
        custom.bash_history_format = BashHistoryFormat::Timestamped;
        assert_eq!(
            commands(&custom),
            ["first\n;not a timestamp\nlast", "final"]
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn parses_null_separated_history() {
        assert_eq!(
            parse_null_or_line_separated_history(b"cargo check\0cargo test\0"),
            ["cargo check", "cargo test"]
        );
    }

    #[test]
    fn provider_history_skips_malformed_utf8_records() {
        assert_eq!(
            parse_null_or_line_separated_history(
                b"first\r\nsecond\0invalid \xff\0 \0literal \xef\xbf\xbd"
            ),
            ["first\r\nsecond", "literal \u{fffd}"]
        );
        assert_eq!(
            parse_null_or_line_separated_history(
                b"first\r\ninvalid \xff\n \r\nliteral \xef\xbf\xbd\nlast\r"
            ),
            ["first", "literal \u{fffd}", "last\r"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn atuin_limits_the_provider_before_reading_its_output() {
        let program =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/atuin-provider.sh");
        let actual = load_atuin_history(
            ShellHistoryContext::default(),
            &program,
            &ShellHistoryOptions {
                max_entries: 20,
                ..Default::default()
            },
        );
        let commands: Vec<_> = actual
            .unwrap()
            .into_iter()
            .map(|entry| entry.command)
            .collect();
        assert_eq!(
            commands,
            (81..=100).map(|n| format!("entry {n}")).collect::<Vec<_>>()
        );
    }

    #[cfg(unix)]
    #[test]
    fn reported_providers_refresh_after_the_launch_directory_is_removed() {
        use std::os::unix::fs::PermissionsExt;

        let root = env::temp_dir().join(format!("term41-provider-cwd-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let launch = root.join("launch");
        fs::create_dir(&launch).unwrap();
        let fish = root.join("fish");
        fs::write(
            &fish,
            b"#!/bin/sh\n[ \"$(pwd -P)\" = \"$HOME\" ] && \
              [ \"$fish_history\" = project ] && \
              [ \"$XDG_DATA_HOME\" = \"$HOME/data\" ] || exit 1\nprintf 'fish entry\\000'\n",
        )
        .unwrap();
        fs::set_permissions(&fish, fs::Permissions::from_mode(0o700)).unwrap();
        let atuin = root.join("atuin");
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/atuin-provider.sh");
        std::os::unix::fs::symlink(fixture, &atuin).unwrap();
        let root = root.canonicalize().unwrap();
        let history = root.join("data/fish/project_history");
        let environment = [
            ("HOME".into(), root.clone().into_os_string()),
            ("SHELL".into(), fish.into_os_string()),
        ];
        let context = ShellHistoryContext {
            environment: Some(&environment),
            cwd: Some(&launch),
        };
        let options = ShellHistoryOptions {
            max_entries: 20,
            ..Default::default()
        };
        let fish_history = Some((history.as_path(), ShellHistorySource::Fish));
        let atuin_history = Some((atuin.as_path(), ShellHistorySource::Atuin));

        let before = load_reported_shell_history(context, &options, atuin_history).unwrap();
        fs::remove_dir(&launch).unwrap();
        let fish_entries = load_reported_shell_history(context, &options, fish_history);
        let atuin_entries = load_reported_shell_history(context, &options, atuin_history);
        fs::remove_dir_all(root).unwrap();

        assert_eq!(fish_entries.unwrap()[0].command, "fish entry");
        assert_eq!(atuin_entries.unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn atuin_replay_history_searches_older_records_when_recent_records_are_multiline() {
        use std::os::unix::fs::PermissionsExt;

        let root = env::temp_dir().join(format!("term41-atuin-replay-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let program = root.join("atuin");
        fs::write(
            &program,
            b"#!/bin/sh\n\
            [ \"$3\" -lt 5 ] || printf 'first\\000'\n\
            [ \"$3\" -lt 4 ] || printf 'second\\000'\n\
            [ \"$3\" -lt 3 ] || printf 'older\\nline\\000'\n\
            printf 'recent\\nline\\000newest\\tword\\000'\n",
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let result = load_reported_shell_history(
            ShellHistoryContext::default(),
            &ShellHistoryOptions {
                max_entries: 2,
                replay_headroom: Some(0),
                ..Default::default()
            },
            Some((&program, ShellHistorySource::Atuin)),
        );
        fs::remove_dir_all(root).unwrap();
        let commands: Vec<_> = result
            .unwrap()
            .into_iter()
            .map(|entry| entry.command)
            .collect();
        assert_eq!(
            commands,
            ["first", "second", "recent\nline", "newest\tword"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn reported_native_history_does_not_disable_an_active_atuin_session() {
        let root =
            std::env::temp_dir().join(format!("term41-atuin-reported-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let program =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/atuin-provider.sh");
        std::os::unix::fs::symlink(program, root.join("atuin")).unwrap();
        let options = ShellHistoryOptions {
            max_entries: 20,
            ..Default::default()
        };
        let empty_environment = [
            ("ATUIN_SESSION".into(), "".into()),
            ("ATUIN_HISTORY_ID".into(), "".into()),
            ("PATH".into(), root.clone().into_os_string()),
        ];
        let empty_context = ShellHistoryContext {
            environment: Some(&empty_environment),
            cwd: Some(&root),
        };
        assert!(
            load_reported_shell_history(empty_context, &options, None)
                .unwrap()
                .is_empty()
        );
        let environment = [
            ("ATUIN_SESSION".into(), "example".into()),
            ("PATH".into(), root.clone().into_os_string()),
        ];
        let context = ShellHistoryContext {
            environment: Some(&environment),
            cwd: Some(&root),
        };
        let entries = load_reported_shell_history(context, &options, None).unwrap();
        let newest = entries.last().unwrap();
        assert_eq!(newest.source, ShellHistorySource::Atuin);
        assert_eq!(newest.command, "entry 100");
        let ps_readline = root.join("psreadline.txt");
        std::fs::write(&ps_readline, "Get-Location\n").unwrap();
        let reported = Some((ps_readline.as_path(), ShellHistorySource::PowerShell));
        let entries = load_reported_shell_history(context, &options, reported).unwrap();
        assert_eq!(entries.last().unwrap().command, "entry 100");
        let options = ShellHistoryOptions {
            prefer_atuin: false,
            ..options
        };
        let entries = load_reported_shell_history(context, &options, reported).unwrap();
        assert_eq!(entries.last().unwrap().command, "Get-Location");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn limits_to_most_recent_entries() {
        let mut recent = RecentCommands::new(&ShellHistoryOptions {
            max_entries: 2,
            ..Default::default()
        });
        for command in ["zero", "one", "two", "three"] {
            recent.push(command);
        }
        let entries = recent.finish(ShellHistorySource::Bash);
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
        let mut recent = RecentCommands::new(&ShellHistoryOptions {
            max_entries: 2,
            ..Default::default()
        });
        for command in ["old", "one", "two", "one", "one"] {
            recent.push(command);
        }
        let entries = recent.finish(ShellHistorySource::Bash);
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

    #[test]
    fn explicit_path_finds_a_bare_program_name() {
        let executable = env::current_exe().unwrap();
        let paths = env::join_paths([executable.parent().unwrap()]).unwrap();
        let key = if cfg!(windows) { "Path" } else { "PATH" };
        let environment = [(key.into(), paths)];
        let context = ShellHistoryContext {
            environment: Some(&environment),
            cwd: None,
        };
        let name = if cfg!(windows) {
            executable.file_stem()
        } else {
            executable.file_name()
        };
        assert_eq!(
            context
                .find_on_path(name.unwrap().to_str().unwrap())
                .as_deref(),
            Some(executable.as_path())
        );
    }
}
