#![deny(unsafe_code)]

mod bash;
mod file_records;
mod provider_process;

use std::collections::HashSet;
use std::collections::VecDeque;
use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::hash::BuildHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::hash::RandomState;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use command_data41::replay_retention::RetainedCommand;
use command_data41::replay_retention::RetentionCount;
use command_data41::replay_retention::RetentionLimit;
use file_records::strip_line_ending;
use provider_process::run_command;
use utils41::FileStamp;
use utils41::executable_search_dirs;
use utils41::lookup_env;

const DEFAULT_MAX_ENTRIES: usize = 1000;
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(750);
const MAX_HISTORY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BASH_PREFIX_SCAN_BYTES: u64 = 16 * MAX_HISTORY_BYTES;
static BASH_TAIL_STARTS: Mutex<VecDeque<BashTailStart>> = Mutex::new(VecDeque::new());

struct BashTailStart {
    path: PathBuf,
    stamp: FileStamp,
    marker: u8,
    format: BashHistoryFormat,
    tail_start: usize,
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
        lookup_env(environment, name).map(OsStr::to_owned)
    }

    fn shell(self) -> Option<OsString> {
        utils41::default_shell_path(|name| self.var(name))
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
        utils41::home_directory(|name| self.var(name))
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
        program: &OsStr,
    ) -> Option<PathBuf> {
        let paths = self.var("PATH")?;
        let mut program = program.to_owned();
        if cfg!(windows) && Path::new(&program).extension().is_none() {
            program.push(".exe");
        }
        executable_search_dirs(&paths)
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

#[derive(Debug, thiserror::Error)]
pub enum ShellHistoryError {
    #[error("unsupported shell: {0:?}")]
    UnsupportedShell(Option<OsString>),
    #[error("failed to run shell history command: {0}")]
    Command(io::Error),
    #[error("shell history command timed out: {0:?}")]
    CommandTimedOut(OsString),
    #[error("shell history command failed: {0:?}")]
    CommandFailed(OsString),
    #[error("no shell history file could be located")]
    HistoryFileMissing,
    #[error("failed to read history file {}: {error}", path.display())]
    HistoryFileRead { path: PathBuf, error: io::Error },
}

pub fn load_current_shell_history(
    options: &ShellHistoryOptions
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    load_shell_history(ShellHistoryContext::default(), options)
}

pub fn load_shell_history(
    context: ShellHistoryContext<'_>,
    options: &ShellHistoryOptions,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    load_shell_history_with_shell(context, options, context.shell())
}

/// Read history using the executable selected by the session launcher.
pub fn load_shell_history_for_shell(
    context: ShellHistoryContext<'_>,
    options: &ShellHistoryOptions,
    shell: OsString,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    load_shell_history_with_shell(context, options, Some(shell))
}

fn load_shell_history_with_shell(
    context: ShellHistoryContext<'_>,
    options: &ShellHistoryOptions,
    shell: Option<OsString>,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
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

/// The effective history source reported by a running shell.
#[derive(Clone, Copy, Debug)]
pub enum ReportedShellHistory<'a> {
    Disabled,
    Atuin {
        program: &'a Path,
    },
    Bash {
        path: &'a Path,
        format: BashHistoryFormat,
        timestamp_marker: u8,
    },
    Zsh {
        path: &'a Path,
    },
    Fish {
        history_path: &'a Path,
        shell: Option<&'a OsStr>,
    },
    PowerShell {
        path: &'a Path,
    },
}

/// Read the reported source. An active Atuin session takes precedence over
/// native history, even if native history is disabled.
pub fn load_reported_shell_history(
    context: ShellHistoryContext<'_>,
    options: &ShellHistoryOptions,
    reported: ReportedShellHistory<'_>,
) -> Result<Vec<ShellHistoryEntry>, ShellHistoryError> {
    use ReportedShellHistory::*;
    if !matches!(reported, Atuin { .. })
        && let Some(Ok(entries)) = active_atuin_history(context, options)
    {
        return Ok(entries);
    }
    match reported {
        Disabled => Ok(Vec::new()),
        Atuin { program } => {
            if !options.prefer_atuin {
                return Ok(Vec::new());
            }
            let is_atuin = program.file_stem().is_some_and(|stem| {
                if cfg!(windows) {
                    stem.eq_ignore_ascii_case("atuin")
                } else {
                    stem == "atuin"
                }
            });
            if !program.is_absolute() || !is_atuin {
                return Err(ShellHistoryError::UnsupportedShell(None));
            }
            load_atuin_history(context, program, options)
        }
        Bash {
            path,
            format,
            timestamp_marker,
        } => load_history_file(
            path,
            ShellHistorySource::Bash,
            &ShellHistoryOptions {
                bash_history_format: format,
                bash_timestamp_marker: timestamp_marker,
                ..*options
            },
        ),
        Zsh { path } => load_history_file(path, ShellHistorySource::Zsh, options),
        Fish {
            history_path,
            shell,
        } => load_reported_fish_history(context, history_path, options, shell),
        PowerShell { path } => load_history_file(path, ShellHistorySource::PowerShell, options),
    }
}

fn active_atuin_history(
    context: ShellHistoryContext<'_>,
    options: &ShellHistoryOptions,
) -> Option<Result<Vec<ShellHistoryEntry>, ShellHistoryError>> {
    if !options.prefer_atuin || !context.has_atuin_session() {
        return None;
    }
    let program = context.find_on_path(OsStr::new("atuin"))?;
    Some(load_atuin_history(context, &program, options))
}

pub fn detect_current_shell() -> Option<ShellHistorySource> {
    detect_shell_provider(ShellHistoryContext::default().shell().as_deref())
}

fn detect_shell_provider(shell: Option<&OsStr>) -> Option<ShellHistorySource> {
    match utils41::detect_shell_kind(shell?)? {
        utils41::ShellKind::Bash => Some(ShellHistorySource::Bash),
        utils41::ShellKind::Zsh => Some(ShellHistorySource::Zsh),
        utils41::ShellKind::Fish => Some(ShellHistorySource::Fish),
        utils41::ShellKind::PowerShell => Some(ShellHistorySource::PowerShell),
        utils41::ShellKind::Nushell => None,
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
    let raw = read_history_tail(path, provider, options)?;
    let mut recent = RecentCommands::new(options);
    let emit = |command: &str| recent.push(command);
    match provider {
        ShellHistorySource::Bash => file_records::visit_bash_history(
            &raw,
            options.bash_timestamp_marker,
            options.bash_history_format,
            emit,
        ),
        ShellHistorySource::Zsh => file_records::visit_zsh_history(&raw, emit),
        ShellHistorySource::PowerShell => file_records::visit_powershell_history(&raw, emit),
        _ => return Err(ShellHistoryError::UnsupportedShell(None)),
    }
    Ok(recent.finish(provider).0)
}

fn history_file_path(
    context: ShellHistoryContext<'_>,
    provider: ShellHistorySource,
) -> Option<PathBuf> {
    if let Some(path) = context.var("HISTFILE") {
        return (!path.is_empty()).then(|| PathBuf::from(path));
    }
    match provider {
        ShellHistorySource::Bash => Some(context.home_directory()?.join(".bash_history")),
        ShellHistorySource::Zsh => {
            let directory = context
                .var("ZDOTDIR")
                .map(PathBuf::from)
                .or_else(|| context.home_directory())?;
            Some(directory.join(".zsh_history"))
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
        let bash_stamp = if start != 0 && provider == ShellHistorySource::Bash {
            bash_tail_stamp(&file, &metadata)
        } else {
            None
        };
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
                if complete_offset > MAX_BASH_PREFIX_SCAN_BYTES {
                    first_complete = bytes.len();
                } else {
                    first_complete += cached_bash_tail_start(
                        path,
                        bash_stamp,
                        &mut file,
                        complete_offset,
                        &bytes[first_complete..],
                        options,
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

fn bash_tail_stamp(
    file: &fs::File,
    metadata: &fs::Metadata,
) -> Option<FileStamp> {
    // Windows reads the length again when stamping the handle. An append can
    // make that length differ from the one used to choose the cutoff.
    let stamp = FileStamp::from_file(file, metadata).ok()?;
    (stamp.byte_len() == metadata.len()).then_some(stamp)
}

fn cached_bash_tail_start(
    path: &Path,
    stamp: Option<FileStamp>,
    file: &mut fs::File,
    offset: u64,
    tail: &[u8],
    options: &ShellHistoryOptions,
) -> io::Result<usize> {
    let marker = options.bash_timestamp_marker;
    let format = options.bash_history_format;
    let mut scan = || bash::timestamped_tail_start(file, offset, tail, marker, format);
    let Some(stamp) = stamp else {
        return scan();
    };
    if let Some(cached) = BASH_TAIL_STARTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|cached| {
            cached.path == path
                && cached.stamp == stamp
                && cached.marker == marker
                && cached.format == format
        })
    {
        if cached.tail_start > tail.len() {
            return Err(io::Error::other("Bash history file changed while reading"));
        }
        return Ok(cached.tail_start);
    }
    let tail_start = scan()?;
    let mut cache = BASH_TAIL_STARTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.retain(|cached| {
        cached.path != path
            || (cached.stamp == stamp && (cached.marker != marker || cached.format != format))
    });
    cache.push_front(BashTailStart {
        path: path.to_owned(),
        stamp,
        marker,
        format,
        tail_start,
    });
    cache.truncate(16);
    Ok(tail_start)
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
    shell: Option<&OsStr>,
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
    let shell = shell
        .map(OsStr::to_owned)
        .or_else(|| {
            context.shell().filter(|shell| {
                detect_shell_provider(Some(shell)) == Some(ShellHistorySource::Fish)
            })
        })
        .or_else(|| {
            context
                .find_on_path(OsStr::new("fish"))
                .map(PathBuf::into_os_string)
        })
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
        let desired = recent.limit.window();
        let (entries, count) = recent.finish(source);
        let next_limit = limit.saturating_mul(2).max(desired).min(i64::MAX as usize);
        if options.replay_headroom.is_none()
            || record_count < limit
            || count.is_full()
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
    limit: RetentionLimit,
}

struct RecentCommand {
    text: String,
    text_hash: u64,
    kind: RetainedCommand,
}

impl Eq for RecentCommand {}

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
        let window = options
            .max_entries
            .saturating_add(options.replay_headroom.unwrap_or(0))
            .max(1);
        let limit = if options.replay_headroom.is_some() {
            RetentionLimit::replay(window)
        } else {
            RetentionLimit::all(window)
        };
        Self {
            commands: Vec::new(),
            hash_builder: RandomState::new(),
            limit,
        }
    }

    fn push(
        &mut self,
        command: &str,
    ) {
        let Some(kind) = self.limit.classify(command) else {
            return;
        };
        self.commands.push(RecentCommand {
            text: command.to_owned(),
            text_hash: self.hash_builder.hash_one(command),
            kind,
        });
        // Compact a batch at a time so a full tail never needs a Vec of all
        // parsed records, and each scan removes at least half of the batch.
        if self.commands.len() >= self.limit.max_retained().saturating_mul(2) {
            self.compact();
        }
    }

    fn compact(&mut self) -> RetentionCount {
        self.commands.reverse();
        let mut seen = HashSet::new();
        let mut count = self.limit.count();
        let keep: Vec<_> = self
            .commands
            .iter()
            .map(|command| {
                if count.needs(command.kind) && seen.insert(command) {
                    count.record(command.kind);
                    true
                } else {
                    false
                }
            })
            .collect();
        let mut keep = keep.into_iter();
        self.commands.retain(|_| keep.next().unwrap());
        self.commands.reverse();
        count
    }

    fn finish(
        mut self,
        source: ShellHistorySource,
    ) -> (Vec<ShellHistoryEntry>, RetentionCount) {
        let count = self.compact();
        let entries = self
            .commands
            .into_iter()
            .map(|command| ShellHistoryEntry {
                command: command.text,
                source,
            })
            .collect();
        (entries, count)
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

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::process::Command;

    use super::*;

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
    fn launched_shell_wins_when_shell_and_comspec_conflict() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/zsh-fc.history");
        let environment = [
            ("SHELL".into(), "cmd.exe".into()),
            ("ComSpec".into(), "zsh.exe".into()),
            ("HISTFILE".into(), fixture.into_os_string()),
        ];
        let context = ShellHistoryContext {
            environment: Some(&environment),
            cwd: None,
        };
        let options = ShellHistoryOptions::default();
        assert!(matches!(
            load_shell_history(context, &options),
            Err(ShellHistoryError::UnsupportedShell(_))
        ));
        let entries = load_shell_history_for_shell(context, &options, "zsh.exe".into()).unwrap();
        assert!(!entries.is_empty());
        assert!(
            entries
                .iter()
                .all(|entry| entry.source == ShellHistorySource::Zsh)
        );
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
    fn cached_bash_tail_offset_rejects_a_shortened_tail() {
        let path =
            env::temp_dir().join(format!("term41-bash-shortened-tail-{}", std::process::id()));
        let prefix = b"#1700000000\n";
        let tail = b"fragment\n#1700000001\nnext\n";
        fs::write(&path, [prefix.as_slice(), tail].concat()).unwrap();
        let mut file = fs::File::open(&path).unwrap();
        let stamp = Some(FileStamp::from_file(&file, &file.metadata().unwrap()).unwrap());
        let options = ShellHistoryOptions::default();
        let offset = prefix.len() as u64;
        assert_eq!(
            cached_bash_tail_start(&path, stamp, &mut file, offset, tail, &options).unwrap(),
            b"fragment\n".len()
        );
        assert!(cached_bash_tail_start(&path, stamp, &mut file, offset, b"x", &options).is_err());
        drop(file);
        fs::remove_file(path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn bash_tail_bypasses_cache_when_an_append_changes_the_stamped_length() {
        use std::io::Write as _;

        let path = env::temp_dir().join(format!("term41-bash-growing-tail-{}", std::process::id()));
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_HISTORY_BYTES)
            .unwrap();
        let file = fs::File::open(&path).unwrap();
        let before_append = file.metadata().unwrap();

        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"next\n")
            .unwrap();
        let stale_stamp = bash_tail_stamp(&file, &before_append);
        let current_stamp = bash_tail_stamp(&file, &file.metadata().unwrap());
        drop(file);
        fs::remove_file(path).unwrap();

        assert!(stale_stamp.is_none());
        assert_eq!(current_stamp.unwrap().byte_len(), MAX_HISTORY_BYTES + 5);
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
    fn capped_bash_lines_ignore_open_quotes_before_the_first_timestamp() {
        let path = env::temp_dir().join(format!("term41-bash-lines-prefix-{}", std::process::id()));
        let options = ShellHistoryOptions {
            bash_history_format: BashHistoryFormat::Lines,
            ..Default::default()
        };
        let commands = |padding: &str| {
            let raw = format!(
                "printf 'unfinished\n#1700000000\necho old #{padding}\n#1700000001\necho \
                 next\n#1700000002\necho last\n"
            );
            fs::write(&path, raw).unwrap();
            load_history_file(&path, ShellHistorySource::Bash, &options)
                .unwrap()
                .into_iter()
                .map(|entry| entry.command)
                .collect::<Vec<_>>()
        };
        let uncapped = commands("");
        let capped = commands(&"x".repeat(MAX_HISTORY_BYTES as usize));
        fs::remove_file(path).unwrap();
        assert_eq!(
            uncapped,
            ["printf 'unfinished", "echo old #", "echo next", "echo last"]
        );
        assert_eq!(capped, uncapped[2..]);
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
                ReportedShellHistory::Bash {
                    path: &path,
                    format: options.bash_history_format,
                    timestamp_marker: options.bash_timestamp_marker,
                },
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
        let fish = root.join("launched-fish");
        fs::write(
            &fish,
            b"#!/bin/sh\n[ \"$(pwd -P)\" = \"$HOME\" ] && \
              [ \"$fish_history\" = project ] && \
              [ \"$XDG_DATA_HOME\" = \"$HOME/data\" ] || exit 1\nprintf 'fish entry\\000'\n",
        )
        .unwrap();
        fs::set_permissions(&fish, fs::Permissions::from_mode(0o700)).unwrap();
        let preferred_fish = root.join("fish");
        fs::write(
            &preferred_fish,
            b"#!/bin/sh\nprintf 'login shell entry\\000'\n",
        )
        .unwrap();
        fs::set_permissions(&preferred_fish, fs::Permissions::from_mode(0o700)).unwrap();
        let atuin = root.join("atuin");
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/atuin-provider.sh");
        std::os::unix::fs::symlink(fixture, &atuin).unwrap();
        let root = root.canonicalize().unwrap();
        let history = root.join("data/fish/project_history");
        let environment = [
            ("HOME".into(), root.clone().into_os_string()),
            ("SHELL".into(), preferred_fish.into_os_string()),
        ];
        let context = ShellHistoryContext {
            environment: Some(&environment),
            cwd: Some(&launch),
        };
        let options = ShellHistoryOptions {
            max_entries: 20,
            ..Default::default()
        };
        let fish_history = ReportedShellHistory::Fish {
            history_path: &history,
            shell: None,
        };
        let atuin_history = ReportedShellHistory::Atuin { program: &atuin };

        let before = load_reported_shell_history(context, &options, atuin_history).unwrap();
        fs::remove_dir(&launch).unwrap();
        let login_shell_entries = load_reported_shell_history(context, &options, fish_history);
        let fish_entries = load_reported_shell_history(
            context,
            &options,
            ReportedShellHistory::Fish {
                history_path: &history,
                shell: Some(fish.as_os_str()),
            },
        );
        let atuin_entries = load_reported_shell_history(context, &options, atuin_history);
        fs::remove_dir_all(root).unwrap();

        assert_eq!(login_shell_entries.unwrap()[0].command, "login shell entry");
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
            ReportedShellHistory::Atuin { program: &program },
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
            load_reported_shell_history(empty_context, &options, ReportedShellHistory::Disabled)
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
        let entries =
            load_reported_shell_history(context, &options, ReportedShellHistory::Disabled).unwrap();
        let newest = entries.last().unwrap();
        assert_eq!(newest.source, ShellHistorySource::Atuin);
        assert_eq!(newest.command, "entry 100");
        let ps_readline = root.join("psreadline.txt");
        std::fs::write(&ps_readline, "Get-Location\n").unwrap();
        let reported = ReportedShellHistory::PowerShell { path: &ps_readline };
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
        let (entries, _) = recent.finish(ShellHistorySource::Bash);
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
        let (entries, _) = recent.finish(ShellHistorySource::Bash);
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
            context.find_on_path(name.unwrap()).as_deref(),
            Some(executable.as_path())
        );
    }

    #[cfg(windows)]
    #[test]
    fn atuin_lookup_ignores_empty_path_entries_but_respects_explicit_dot() {
        let cwd = env::temp_dir().join(format!("term41-atuin-path-{}", std::process::id()));
        fs::create_dir(&cwd).unwrap();
        let executable = cwd.join("atuin.exe");
        fs::write(&executable, b"").unwrap();
        let empty_entries = [("Path".into(), ";missing;;".into())];
        let explicit_dot = [("Path".into(), ".;missing".into())];
        let context = ShellHistoryContext {
            environment: Some(&empty_entries),
            cwd: Some(&cwd),
        };

        let without_dot = context.find_on_path(OsStr::new("atuin"));
        let with_dot = ShellHistoryContext {
            environment: Some(&explicit_dot),
            ..context
        }
        .find_on_path(OsStr::new("atuin"));

        fs::remove_file(&executable).unwrap();
        fs::remove_dir(&cwd).unwrap();
        assert_eq!(without_dot, None);
        assert_eq!(with_dot, Some(executable));
    }
}
