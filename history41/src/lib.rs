#![forbid(unsafe_code)]

//! Durable command-history storage for term41.
//!
//! This crate owns the database schema and synchronous store/query operations.
//! Callers decide how to schedule those operations.

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use parking_lot::Mutex;
use rusqlite::Connection;
use rusqlite::ErrorCode;
use rusqlite::OpenFlags;
use rusqlite::OptionalExtension;
use rusqlite::Transaction;
use rusqlite::TransactionBehavior;
use rusqlite::params;
use tether_map::LinkedHashMap;
use utils41::ReplayEligibility;
use utils41::replay_eligibility;

const MILLIS_PER_SEC: u64 = 1_000;
const DEFAULT_MAX_ENTRIES_PER_CWD: usize = 200;
const DEFAULT_MAX_GLOBAL_ENTRIES: usize = 4_000;
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(250);
const STORE_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(10), Duration::from_millis(25)];

type HistoryEntryMap = LinkedHashMap<String, HistoryEntry>;

#[derive(Debug, Clone)]
pub struct HistoryStore {
    reader: Arc<Mutex<Connection>>,
    writer: Arc<Mutex<Connection>>,
    _live_lock: Arc<HeldLock>,
}

#[derive(Debug)]
struct HeldLock(fs::File);

impl Drop for HeldLock {
    fn drop(&mut self) {
        // On Unix a child between fork and exec can briefly inherit this
        // descriptor. Release ownership even if that copy is still open.
        let _ = self.0.unlock();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreCommandRequest {
    pub command: String,
    pub cwd: PathBuf,
    pub submitted_at: SystemTime,
    pub retention: HistoryRetention,
    pub ignore_leading_space: bool,
}

impl Default for StoreCommandRequest {
    fn default() -> Self {
        Self {
            command: String::new(),
            cwd: PathBuf::new(),
            submitted_at: UNIX_EPOCH,
            retention: HistoryRetention::default(),
            ignore_leading_space: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryRetention {
    pub max_entries_per_cwd: usize,
    pub max_global_entries: usize,
}

impl Default for HistoryRetention {
    fn default() -> Self {
        Self {
            max_entries_per_cwd: DEFAULT_MAX_ENTRIES_PER_CWD,
            max_global_entries: DEFAULT_MAX_GLOBAL_ENTRIES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryQuery {
    pub cwd: PathBuf,
    pub limit: usize,
    /// Fill remaining recall slots from global history, including older
    /// commands from `cwd` that have aged out of its per-directory records.
    pub include_global_fallback: bool,
}

impl HistoryQuery {
    pub fn cwd(
        cwd: impl Into<PathBuf>,
        limit: usize,
    ) -> Self {
        Self {
            cwd: cwd.into(),
            limit,
            include_global_fallback: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub command: String,
    pub cwd: PathBuf,
    pub submitted_at: SystemTime,
    pub source: HistoryEntrySource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredHistoryEntry {
    pub command: String,
    pub cwd: PathBuf,
    pub submitted_at: SystemTime,
    pub key: HistoryEntryKey,
}

impl StoredHistoryEntry {
    /// An unambiguous directory label, including for previously stored paths
    /// whose display spelling lost native bytes.
    pub fn directory_label(&self) -> String {
        let key = &self.key.cwd_key;
        if let Some(units) = key.strip_prefix("\0unix:")
            && let Some(bytes) =
                parse_native_path_units(units, 2, |part| u8::from_str_radix(part, 16).ok())
        {
            use std::fmt::Write;
            let mut label = String::new();
            for chunk in bytes.utf8_chunks() {
                label.push_str(&chunk.valid().replace('\\', "\\\\"));
                for byte in chunk.invalid() {
                    write!(label, "\\x{byte:02x}").unwrap();
                }
            }
            return label;
        }
        if let Some(units) = key.strip_prefix("\0utf16:")
            && let Some(units) =
                parse_native_path_units(units, 4, |part| u16::from_str_radix(part, 16).ok())
        {
            use std::fmt::Write;
            let mut label = String::new();
            for unit in char::decode_utf16(units) {
                match unit {
                    Ok('\\') => label.push_str("\\\\"),
                    Ok(ch) => label.push(ch),
                    Err(error) => {
                        write!(label, "\\u{{{:04x}}}", error.unpaired_surrogate()).unwrap()
                    }
                }
            }
            return label;
        }
        if key.starts_with("\0legacy:") {
            return format!(
                "\\legacy: {}",
                self.cwd.to_string_lossy().replace('\\', "\\\\")
            );
        }
        key.replace('\\', "\\\\")
    }
}

fn parse_native_path_units<T>(
    text: &str,
    width: usize,
    parse: impl Fn(&str) -> Option<T>,
) -> Option<Vec<T>> {
    if !text.len().is_multiple_of(width) || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(width)
        .map(|start| parse(&text[start..start + width]))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HistoryEntryKey {
    cwd_key: String,
    command: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryEntrySource {
    Cwd,
    GlobalFallback,
}

#[derive(Debug)]
pub enum HistoryError {
    Io(std::io::Error),
    Database(rusqlite::Error),
    TimestampOutOfRange(u64),
    UnsupportedSchema(u32),
}

impl fmt::Display for HistoryError {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "history I/O error: {error}"),
            Self::Database(error) => write!(f, "history database error: {error}"),
            Self::UnsupportedSchema(version) => {
                write!(f, "unsupported history schema version {version}")
            }
            Self::TimestampOutOfRange(millis) => {
                write!(f, "history timestamp out of SQLite INTEGER range: {millis}")
            }
        }
    }
}

impl Error for HistoryError {}

impl HistoryError {
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Database(error)
            if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy))
    }
}

impl From<std::io::Error> for HistoryError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for HistoryError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

pub fn open(path: &Path) -> Result<HistoryStore, HistoryError> {
    open_with_recovery(path, false)
}

fn open_store(path: &Path) -> Result<(Connection, Connection), HistoryError> {
    #[cfg(unix)]
    create_private_database(path)?;
    let writer = open_connection(path)?;
    initialize_schema(&writer)?;
    let reader = open_connection(path)?;
    Ok((reader, writer))
}

fn prepare_parent(
    path: &Path,
    private_parent: bool,
) -> Result<(), HistoryError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent)?;
        #[cfg(unix)]
        if private_parent {
            restrict_permissions(&fs::File::open(parent)?, 0o700)?;
        }
        #[cfg(not(unix))]
        let _ = private_parent;
    }
    Ok(())
}

/// Preserve a corrupt database and its sidecars, then open a fresh database.
/// On Unix, restrict access to the database directory as well as the file.
/// Call this only for a dedicated directory owned by the application.
/// Returns a `WouldBlock` I/O error if another process is opening the database,
/// or if recovery is needed while another store is still using it.
pub fn open_recovering(path: &Path) -> Result<HistoryStore, HistoryError> {
    open_with_recovery(path, true)
}

fn open_with_recovery(
    path: &Path,
    recover: bool,
) -> Result<HistoryStore, HistoryError> {
    open_with(path, recover, open_store)
}

fn open_with(
    path: &Path,
    recover: bool,
    mut open_store: impl FnMut(&Path) -> Result<(Connection, Connection), HistoryError>,
) -> Result<HistoryStore, HistoryError> {
    prepare_parent(path, recover)?;
    let open_lock = lock_file(path, ".open.lock")?;
    if recover {
        try_lock_result(open_lock.try_lock())?;
    } else {
        open_lock.lock()?;
    }
    let _open_lock = HeldLock(open_lock);
    let live_lock = HeldLock(lock_file(path, ".live.lock")?);
    // The open lock prevents another opener from acquiring a shared lock
    // between quarantine and taking our lifetime lock.
    let (reader, writer) = match open_store(path) {
        Err(HistoryError::Database(rusqlite::Error::SqliteFailure(error, _)))
            if recover
                && matches!(
                    error.code,
                    ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase
                ) =>
        {
            try_lock_result(live_lock.0.try_lock())?;
            quarantine_database(path)?;
            let connections = open_store(path)?;
            live_lock.0.unlock()?;
            connections
        }
        result => result?,
    };
    try_lock_result(live_lock.0.try_lock_shared())?;
    Ok(HistoryStore {
        reader: Arc::new(Mutex::new(reader)),
        writer: Arc::new(Mutex::new(writer)),
        _live_lock: Arc::new(live_lock),
    })
}

fn lock_file(
    path: &Path,
    suffix: &str,
) -> std::io::Result<fs::File> {
    let mut lock_name = path.as_os_str().to_owned();
    lock_name.push(suffix);
    fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_name)
}

fn try_lock_result(result: Result<(), std::fs::TryLockError>) -> std::io::Result<()> {
    result.map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => std::io::ErrorKind::WouldBlock.into(),
        std::fs::TryLockError::Error(error) => error,
    })
}

fn quarantine_database(path: &Path) -> Result<(), HistoryError> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let backup = path.with_extension(format!("corrupt-{}-{nonce}", std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&backup)?;
    }
    #[cfg(not(unix))]
    fs::create_dir(&backup)?;
    let mut moved = Vec::new();
    for suffix in ["-wal", "-shm", ""] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let source = PathBuf::from(name);
        let target = backup.join(
            source
                .file_name()
                .ok_or(std::io::ErrorKind::InvalidInput)
                .map_err(std::io::Error::from)?,
        );
        match fs::rename(&source, &target) {
            Ok(()) => moved.push((source, target)),
            Err(error) if !suffix.is_empty() && error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                for (source, target) in moved.into_iter().rev() {
                    let _ = fs::rename(target, source);
                }
                return Err(error.into());
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn create_private_database(path: &Path) -> Result<(), HistoryError> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;

    // Closing a descriptor for an existing database releases this process's
    // POSIX record locks on the inode, including locks held by SQLite.
    match fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "history database is not a regular file",
        )
        .into());
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(unix)]
fn restrict_permissions(
    file: &fs::File,
    private_mode: u32,
) -> Result<(), HistoryError> {
    use std::os::unix::fs::PermissionsExt;

    if file.metadata()?.permissions().mode() & 0o077 != 0 {
        file.set_permissions(fs::Permissions::from_mode(private_mode))?;
    }
    Ok(())
}

pub fn store_command(
    store: &HistoryStore,
    request: StoreCommandRequest,
) -> Result<(), HistoryError> {
    let key = DirectoryKey::resolve(&request.cwd);
    store_command_in_directory(store, request, key)
}

/// Store a command under an already resolved directory identity. The
/// request's path is retained for display.
pub fn store_command_in_directory(
    store: &HistoryStore,
    request: StoreCommandRequest,
    key: DirectoryKey,
) -> Result<(), HistoryError> {
    store_command_if_allowed(store, request, key).map(|_| ())
}

/// Store the command and report whether it was committed.
pub fn store_command_if_allowed(
    store: &HistoryStore,
    request: StoreCommandRequest,
    key: DirectoryKey,
) -> Result<bool, HistoryError> {
    if should_skip_command(&request) {
        return Ok(false);
    }

    let cwd = ResolvedCwd {
        key: key.0,
        display: path_to_string(&request.cwd),
    };
    let submitted_at_millis = system_time_to_millis(request.submitted_at);
    let submitted_at_sql = millis_to_sql(submitted_at_millis)?;
    for delay in STORE_RETRY_DELAYS {
        match store_command_once(store, &request, &cwd, submitted_at_sql) {
            Err(error) if error.is_busy() => {
                std::thread::sleep(delay);
            }
            result => return result.map(|()| true),
        }
    }
    store_command_once(store, &request, &cwd, submitted_at_sql).map(|()| true)
}

fn store_command_once(
    store: &HistoryStore,
    request: &StoreCommandRequest,
    cwd: &ResolvedCwd,
    submitted_at_sql: i64,
) -> Result<(), HistoryError> {
    let mut conn = store.writer.lock();
    // A deferred read transaction can get SQLITE_BUSY when promoted to a
    // write transaction even when a busy timeout is set.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let submission_order = next_submission_order(&tx)?;
    if let Some(previous) = most_recent_cwd_command(&tx, &cwd.key)?
        && previous.command == request.command
    {
        tx.execute("DELETE FROM commands_by_cwd WHERE id = ?1", [previous.id])?;
        if let Some(order) = previous.submission_order {
            tx.execute(
                "DELETE FROM commands_global WHERE submission_order = ?1",
                [order],
            )?;
        } else {
            tx.execute(
                "DELETE FROM commands_global WHERE id = (
                    SELECT id FROM commands_global
                    WHERE cwd_key = ?1 AND command = ?2 AND submitted_millis = ?3
                      AND submission_order IS NULL
                    ORDER BY id DESC LIMIT 1
                )",
                params![cwd.key, request.command, previous.submitted_millis],
            )?;
        }
    }
    insert_cwd_record(
        &tx,
        cwd,
        &request.command,
        submitted_at_sql,
        submission_order,
    )?;
    insert_global_record(
        &tx,
        cwd,
        &request.command,
        submitted_at_sql,
        submission_order,
    )?;
    trim_cwd_table(&tx, &cwd.key, request.retention.max_entries_per_cwd.max(1))?;
    trim_global_table(&tx, request.retention.max_global_entries.max(1))?;
    tx.commit()?;
    Ok(())
}

pub fn trim_to_retention(
    store: &HistoryStore,
    retention: HistoryRetention,
) -> Result<usize, HistoryError> {
    let mut conn = store.writer.lock();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let deleted_from_directories = tx.execute(
        "\
        DELETE FROM commands_by_cwd
        WHERE id IN (
            SELECT id FROM (
                SELECT id, ROW_NUMBER() OVER (PARTITION BY cwd_key ORDER BY id DESC) AS rank
                FROM commands_by_cwd
            ) WHERE rank > ?1
        )
        ",
        [retention_offset(retention.max_entries_per_cwd.max(1))],
    )?;
    let deleted_from_global = trim_global_table(&tx, retention.max_global_entries.max(1))?;
    tx.commit()?;
    Ok(deleted_from_directories + deleted_from_global)
}

pub fn recent_commands(
    store: &HistoryStore,
    query: HistoryQuery,
) -> Result<Vec<HistoryEntry>, HistoryError> {
    let key = DirectoryKey::resolve(&query.cwd);
    recent_commands_in_directory(store, query, key)
}

/// Read history for a directory whose identity was captured by the caller.
pub fn recent_commands_in_directory(
    store: &HistoryStore,
    query: HistoryQuery,
    key: DirectoryKey,
) -> Result<Vec<HistoryEntry>, HistoryError> {
    recent_commands_matching(store, query, key, RecentCommandSelection::All)
}

/// Return the newest replayable commands, with enough older single-line entries
/// to fill the same limit when multiline replay is unavailable.
pub fn recent_commands_for_replay(
    store: &HistoryStore,
    query: HistoryQuery,
    key: DirectoryKey,
) -> Result<Vec<HistoryEntry>, HistoryError> {
    recent_commands_matching(store, query, key, RecentCommandSelection::Replayable)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecentCommandSelection {
    All,
    Replayable,
}

fn recent_commands_matching(
    store: &HistoryStore,
    query: HistoryQuery,
    key: DirectoryKey,
    selection: RecentCommandSelection,
) -> Result<Vec<HistoryEntry>, HistoryError> {
    if query.limit == 0 {
        return Ok(Vec::new());
    }

    let mut conn = store.reader.lock();
    let transaction = conn.transaction()?;
    let mut recent = RecentCommands {
        entries: HistoryEntryMap::with_capacity(query.limit.min(1024)),
        limit: query.limit,
        selection,
        single_line_count: 0,
    };
    append_recent_cwd_entries(&transaction, &key.0, &mut recent)?;
    if query.include_global_fallback && !recent.is_full() {
        append_global_fallback(&transaction, &mut recent)?;
    }
    transaction.commit()?;
    Ok(recent.entries.into_iter().map(|(_, entry)| entry).collect())
}

/// A token that changes when another connection commits to this database.
/// Compare tokens from the same store only.
pub fn external_data_version(store: &HistoryStore) -> Result<i64, HistoryError> {
    Ok(store
        .writer
        .lock()
        .pragma_query_value(None, "data_version", |row| row.get(0))?)
}

pub fn all_commands(store: &HistoryStore) -> Result<Vec<StoredHistoryEntry>, HistoryError> {
    let conn = store.reader.lock();
    let mut stmt = conn.prepare(
        "\
        SELECT cwd_key, display_cwd, command, submitted_millis, submission_order, id,
               0 AS source_order
        FROM commands_global
        UNION ALL
        SELECT cwd_key, display_cwd, command, submitted_millis, submission_order, id,
               1 AS source_order
        FROM commands_by_cwd
        ORDER BY submission_order DESC, id DESC, source_order
        ",
    )?;
    let rows = stmt.query_map([], stored_history_entry_from_row)?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        let entry = row?;
        if seen.insert(entry.key.clone()) {
            out.push(entry);
        }
    }
    Ok(out)
}

#[derive(Debug, Default)]
pub struct DeletionOutcome {
    pub deleted_rows: usize,
    /// Logical entries removed by `delete_entries`.
    pub deleted_entries: usize,
    /// A cleanup failure after the deletion committed.
    pub cleanup_error: Option<HistoryError>,
}

pub fn clear_all(store: &HistoryStore) -> Result<DeletionOutcome, HistoryError> {
    clear_all_with_cleanup_cancel(store, || false)
}

/// Clear all rows before running compaction. Canceling compaction leaves the
/// deletion committed and reports the interruption in `cleanup_error`.
pub fn clear_all_with_cleanup_cancel(
    store: &HistoryStore,
    cancel_cleanup: impl FnMut() -> bool + Send + 'static,
) -> Result<DeletionOutcome, HistoryError> {
    delete_with_cleanup(store, delete_all_rows, |conn| {
        conn.progress_handler(32, Some(cancel_cleanup))?;
        let vacuum = conn.execute_batch("VACUUM");
        conn.progress_handler(0, None::<fn() -> bool>)?;
        vacuum?;
        checkpoint_history(conn)
    })
}

fn delete_all_rows(tx: &Transaction<'_>) -> Result<usize, HistoryError> {
    Ok(tx.execute("DELETE FROM commands_by_cwd", [])?
        + tx.execute("DELETE FROM commands_global", [])?)
}

fn delete_with_cleanup(
    store: &HistoryStore,
    delete_rows: impl FnOnce(&Transaction<'_>) -> Result<usize, HistoryError>,
    cleanup: impl FnOnce(&mut Connection) -> Result<(), HistoryError>,
) -> Result<DeletionOutcome, HistoryError> {
    let mut conn = store.writer.lock();
    let tx = conn.transaction()?;
    let deleted_rows = delete_rows(&tx)?;
    tx.commit()?;
    Ok(DeletionOutcome {
        deleted_rows,
        deleted_entries: 0,
        cleanup_error: cleanup(&mut conn).err(),
    })
}

fn checkpoint_history(conn: &Connection) -> Result<(), HistoryError> {
    let busy: bool = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    if busy {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("history WAL checkpoint is busy".to_owned()),
        )
        .into());
    }
    Ok(())
}

pub fn clear_cwd(
    store: &HistoryStore,
    cwd: &Path,
) -> Result<DeletionOutcome, HistoryError> {
    clear_directory(store, &DirectoryKey::resolve(cwd))
}

/// The exact history key for a directory, resolved before asking for
/// confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryKey(String);

impl DirectoryKey {
    pub fn resolve(path: &Path) -> Self {
        Self(resolve_cwd(path).key)
    }

    /// Use a physical path reported by the shell without resolving it again.
    pub fn from_physical_path(path: &Path) -> Self {
        #[cfg(windows)]
        if let Ok(path) = std::path::absolute(path)
            && let Some(path) = path.to_str()
        {
            // SQLite keys from canonicalize use the verbatim form on Windows.
            let key = if path.starts_with(r"\\?\") {
                path.to_owned()
            } else if let Some(unc) = path.strip_prefix(r"\\") {
                format!(r"\\?\UNC\{unc}")
            } else {
                format!(r"\\?\{path}")
            };
            return Self(key);
        }
        Self(native_path_key(path))
    }
}

pub fn clear_directory(
    store: &HistoryStore,
    key: &DirectoryKey,
) -> Result<DeletionOutcome, HistoryError> {
    delete_with_cleanup(
        store,
        |tx| delete_directory_rows(tx, &key.0),
        |conn| checkpoint_history(conn),
    )
}

pub fn delete_entries(
    store: &HistoryStore,
    keys: &[HistoryEntryKey],
) -> Result<DeletionOutcome, HistoryError> {
    if keys.is_empty() {
        return Ok(DeletionOutcome::default());
    }

    let mut keys = keys.to_vec();
    keys.sort();
    keys.dedup();

    let mut deleted_entries = 0;
    let mut outcome = delete_with_cleanup(
        store,
        |tx| {
            let mut deleted = 0;
            for key in keys {
                let rows = delete_cwd_command_rows(tx, &key.cwd_key, &key.command)?
                    + delete_global_command_rows(tx, &key.cwd_key, &key.command)?;
                deleted += rows;
                deleted_entries += usize::from(rows != 0);
            }
            Ok(deleted)
        },
        |conn| checkpoint_history(conn),
    )?;
    outcome.deleted_entries = deleted_entries;
    Ok(outcome)
}

fn open_connection(path: &Path) -> Result<Connection, HistoryError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    #[cfg(not(unix))]
    let flags = flags | OpenFlags::SQLITE_OPEN_CREATE;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    conn.execute_batch(
        "\
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        PRAGMA secure_delete = ON;
        ",
    )?;
    Ok(conn)
}

fn initialize_schema(conn: &Connection) -> Result<(), HistoryError> {
    const SCHEMA_VERSION: u32 = 3;
    let version = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(HistoryError::UnsupportedSchema(version));
    }
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let version = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(HistoryError::UnsupportedSchema(version));
    }
    transaction.execute_batch(
        "\
        CREATE TABLE IF NOT EXISTS commands_by_cwd (
            id INTEGER PRIMARY KEY,
            cwd_key TEXT NOT NULL,
            display_cwd TEXT NOT NULL,
            command TEXT NOT NULL,
            submitted_millis INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS commands_by_cwd_insertion_order
            ON commands_by_cwd (cwd_key, id DESC);

        CREATE TABLE IF NOT EXISTS commands_global (
            id INTEGER PRIMARY KEY,
            cwd_key TEXT NOT NULL,
            display_cwd TEXT NOT NULL,
            command TEXT NOT NULL,
            submitted_millis INTEGER NOT NULL
        );
        ",
    )?;
    if version < 2 {
        // A replacement character may be literal or stand for any invalid
        // byte sequence. Keep these entries available to global history and
        // explicit deletion without attributing them to a live directory.
        transaction.execute_batch(
            "UPDATE commands_by_cwd SET cwd_key = char(0) || 'legacy:' || cwd_key
                 WHERE instr(cwd_key, char(65533)) > 0 OR instr(cwd_key, char(0)) > 0;
             UPDATE commands_global SET cwd_key = char(0) || 'legacy:' || cwd_key
                 WHERE instr(cwd_key, char(65533)) > 0 OR instr(cwd_key, char(0)) > 0;",
        )?;
    }
    if version < 3 {
        transaction.execute_batch(
            "ALTER TABLE commands_by_cwd ADD COLUMN submission_order INTEGER;
             ALTER TABLE commands_global ADD COLUMN submission_order INTEGER;
             CREATE UNIQUE INDEX commands_global_submission_order
                 ON commands_global (submission_order) WHERE submission_order IS NOT NULL;
             DROP INDEX IF EXISTS commands_by_cwd_recent;
             DROP INDEX IF EXISTS commands_global_recent;",
        )?;
        // Rewriting the same version changes data_version on other connections.
        transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    // These indexes also apply to existing version 3 databases. Older builds
    // can still use the same tables and schema version.
    transaction.execute_batch(
        "CREATE INDEX IF NOT EXISTS commands_by_cwd_entry_key
             ON commands_by_cwd (cwd_key, command);
         CREATE INDEX IF NOT EXISTS commands_global_entry_key
             ON commands_global (cwd_key, command);",
    )?;
    transaction.commit()?;
    conn.execute_batch("PRAGMA journal_mode = WAL;")?;
    Ok(())
}

fn should_skip_command(request: &StoreCommandRequest) -> bool {
    request.command.trim().is_empty()
        || request.command.starts_with(char::is_whitespace) && request.ignore_leading_space
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedCwd {
    key: String,
    display: String,
}

fn resolve_cwd(path: &Path) -> ResolvedCwd {
    let display = path_to_string(path);
    let canonical = fs::canonicalize(path).ok();
    let key = native_path_key(canonical.as_deref().unwrap_or(path));
    ResolvedCwd { key, display }
}

fn native_path_key(path: &Path) -> String {
    if let Some(text) = path.to_str().filter(|text| !text.contains('\0')) {
        return text.to_owned();
    }
    use std::fmt::Write;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStrExt;

    // Use the native representation for persistent keys. In particular,
    // OsStr::as_encoded_bytes does not promise a stable on-disk encoding.
    #[cfg(windows)]
    let (mut key, units) = ("\0utf16:".to_owned(), path.as_os_str().encode_wide());
    #[cfg(unix)]
    let (mut key, units) = {
        use std::os::unix::ffi::OsStrExt;
        (
            "\0unix:".to_owned(),
            path.as_os_str().as_bytes().iter().copied(),
        )
    };
    for unit in units {
        write!(key, "{:0width$x}", unit, width = size_of_val(&unit) * 2).unwrap();
    }
    key
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn next_submission_order(tx: &Transaction<'_>) -> Result<i64, HistoryError> {
    Ok(tx.query_row(
        "SELECT 1 + max(
            coalesce((SELECT submission_order FROM commands_by_cwd ORDER BY id DESC LIMIT 1), 0),
            coalesce((SELECT submission_order FROM commands_global ORDER BY id DESC LIMIT 1), 0)
        )",
        [],
        |row| row.get(0),
    )?)
}

struct CwdRecord {
    id: i64,
    command: String,
    submitted_millis: i64,
    submission_order: Option<i64>,
}

fn most_recent_cwd_command(
    tx: &Transaction<'_>,
    cwd_key: &str,
) -> Result<Option<CwdRecord>, HistoryError> {
    Ok(tx
        .query_row(
            "\
            SELECT id, command, submitted_millis, submission_order
            FROM commands_by_cwd
            WHERE cwd_key = ?1
            ORDER BY id DESC
            LIMIT 1
            ",
            params![cwd_key],
            |row| {
                Ok(CwdRecord {
                    id: row.get(0)?,
                    command: row.get(1)?,
                    submitted_millis: row.get(2)?,
                    submission_order: row.get(3)?,
                })
            },
        )
        .optional()?)
}

fn insert_cwd_record(
    tx: &Transaction<'_>,
    cwd: &ResolvedCwd,
    command: &str,
    submitted_millis: i64,
    submission_order: i64,
) -> Result<(), HistoryError> {
    tx.execute(
        "\
        INSERT INTO commands_by_cwd (cwd_key, display_cwd, command, submitted_millis, \
         submission_order)
        VALUES (?1, ?2, ?3, ?4, ?5)
        ",
        params![
            cwd.key.as_str(),
            cwd.display.as_str(),
            command,
            submitted_millis,
            submission_order
        ],
    )?;
    Ok(())
}

fn insert_global_record(
    tx: &Transaction<'_>,
    cwd: &ResolvedCwd,
    command: &str,
    submitted_millis: i64,
    submission_order: i64,
) -> Result<(), HistoryError> {
    tx.execute(
        "\
        INSERT INTO commands_global (cwd_key, display_cwd, command, submitted_millis, \
         submission_order)
        VALUES (?1, ?2, ?3, ?4, ?5)
        ",
        params![
            cwd.key.as_str(),
            cwd.display.as_str(),
            command,
            submitted_millis,
            submission_order
        ],
    )?;
    Ok(())
}

fn append_recent_cwd_entries(
    conn: &Connection,
    cwd_key: &str,
    recent: &mut RecentCommands,
) -> Result<(), HistoryError> {
    let mut stmt = conn.prepare(
        "\
        SELECT display_cwd, command, submitted_millis
        FROM commands_by_cwd
        WHERE cwd_key = ?1
        ORDER BY id DESC
        ",
    )?;
    let rows = stmt.query_map(params![cwd_key], |row| {
        history_entry_from_row(row, HistoryEntrySource::Cwd)
    })?;
    recent.append(rows)
}

fn append_global_fallback(
    conn: &Connection,
    recent: &mut RecentCommands,
) -> Result<(), HistoryError> {
    let mut stmt = conn.prepare(
        "\
        SELECT display_cwd, command, submitted_millis
        FROM commands_global
        ORDER BY id DESC
        ",
    )?;
    let rows = stmt.query_map([], |row| {
        history_entry_from_row(row, HistoryEntrySource::GlobalFallback)
    })?;
    recent.append(rows)
}

struct RecentCommands {
    entries: HistoryEntryMap,
    limit: usize,
    selection: RecentCommandSelection,
    single_line_count: usize,
}

impl RecentCommands {
    fn is_full(&self) -> bool {
        self.entries.len() >= self.limit
            && (self.selection == RecentCommandSelection::All
                || self.single_line_count >= self.limit)
    }

    fn append(
        &mut self,
        rows: impl Iterator<Item = rusqlite::Result<HistoryEntry>>,
    ) -> Result<(), HistoryError> {
        for row in rows {
            let entry = row?;
            let single_line = match self.selection {
                RecentCommandSelection::All => false,
                RecentCommandSelection::Replayable => match replay_eligibility(&entry.command) {
                    ReplayEligibility::SingleLine => true,
                    ReplayEligibility::Multiline => false,
                    ReplayEligibility::Blank | ReplayEligibility::UnsupportedControl => continue,
                },
            };
            if (self.entries.len() >= self.limit && !single_line)
                || self.entries.get(&entry.command).is_some()
            {
                continue;
            }
            self.single_line_count += usize::from(single_line);
            self.entries.insert(entry.command.clone(), entry);
            if self.is_full() {
                break;
            }
        }
        Ok(())
    }
}

fn history_entry_from_row(
    row: &rusqlite::Row<'_>,
    source: HistoryEntrySource,
) -> rusqlite::Result<HistoryEntry> {
    let display_cwd: String = row.get(0)?;
    let command: String = row.get(1)?;
    let submitted_millis: i64 = row.get(2)?;
    Ok(HistoryEntry {
        command,
        cwd: PathBuf::from(display_cwd),
        submitted_at: sql_millis_to_system_time(submitted_millis),
        source,
    })
}

fn stored_history_entry_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredHistoryEntry> {
    let cwd_key: String = row.get(0)?;
    let display_cwd: String = row.get(1)?;
    let command: String = row.get(2)?;
    let submitted_millis: i64 = row.get(3)?;
    Ok(StoredHistoryEntry {
        command: command.clone(),
        cwd: PathBuf::from(display_cwd),
        submitted_at: sql_millis_to_system_time(submitted_millis),
        key: HistoryEntryKey { cwd_key, command },
    })
}

fn trim_cwd_table(
    tx: &Transaction<'_>,
    cwd_key: &str,
    limit: usize,
) -> Result<(), HistoryError> {
    // Row IDs follow insertion order even if the wall clock runs backward.
    tx.execute(
        "\
        DELETE FROM commands_by_cwd
        WHERE id IN (
            SELECT id
            FROM commands_by_cwd
            WHERE cwd_key = ?1
            ORDER BY id DESC
            LIMIT -1 OFFSET ?2
        )
        ",
        params![cwd_key, retention_offset(limit)],
    )?;
    Ok(())
}

fn delete_directory_rows(
    tx: &Transaction<'_>,
    cwd_key: &str,
) -> Result<usize, HistoryError> {
    Ok(tx.execute(
        "DELETE FROM commands_by_cwd WHERE cwd_key = ?1",
        params![cwd_key],
    )? + tx.execute(
        "DELETE FROM commands_global WHERE cwd_key = ?1",
        params![cwd_key],
    )?)
}

fn delete_cwd_command_rows(
    tx: &Transaction<'_>,
    cwd_key: &str,
    command: &str,
) -> Result<usize, HistoryError> {
    Ok(tx.execute(
        "DELETE FROM commands_by_cwd WHERE cwd_key = ?1 AND command = ?2",
        params![cwd_key, command],
    )?)
}

fn delete_global_command_rows(
    tx: &Transaction<'_>,
    cwd_key: &str,
    command: &str,
) -> Result<usize, HistoryError> {
    Ok(tx.execute(
        "DELETE FROM commands_global WHERE cwd_key = ?1 AND command = ?2",
        params![cwd_key, command],
    )?)
}

fn trim_global_table(
    tx: &Transaction<'_>,
    limit: usize,
) -> Result<usize, HistoryError> {
    // A standalone count(*) lets SQLite count B-tree entries without stepping
    // through every retained row. A negative LIMIT would delete all history.
    Ok(tx.execute(
        "\
        DELETE FROM commands_global
        WHERE id IN (
            SELECT id
            FROM commands_global
            ORDER BY id ASC
            LIMIT max(0, (SELECT count(*) FROM commands_global) - ?1)
        )
        ",
        params![retention_offset(limit)],
    )?)
}

fn retention_offset(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

fn system_time_to_millis(time: SystemTime) -> u64 {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    duration
        .as_secs()
        .saturating_mul(MILLIS_PER_SEC)
        .saturating_add(u64::from(duration.subsec_millis()))
}

fn millis_to_sql(millis: u64) -> Result<i64, HistoryError> {
    i64::try_from(millis).map_err(|_| HistoryError::TimestampOutOfRange(millis))
}

fn sql_millis_to_system_time(millis: i64) -> SystemTime {
    let millis = u64::try_from(millis).unwrap_or(0);
    let secs = millis / MILLIS_PER_SEC;
    let submillis = millis % MILLIS_PER_SEC;
    UNIX_EPOCH + Duration::from_secs(secs) + Duration::from_millis(submillis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovering_open_defers_replacement_until_the_last_store_closes() {
        use std::io::BufRead;
        use std::io::Write;
        use std::process::Stdio;

        const CHILD_DATABASE: &str = "TERM41_TEST_LIVE_HISTORY_DATABASE";
        if let Some(path) = std::env::var_os(CHILD_DATABASE) {
            let store = open(Path::new(&path)).unwrap();
            println!("history store is live");
            std::io::stdout().flush().unwrap();
            std::io::stdin()
                .lock()
                .read_line(&mut String::new())
                .unwrap();
            drop(store);
            return;
        }

        let root = temp_root("recovering_open_defers_replacement");
        let path = root.join("history.sqlite3");
        let store = open(&path).unwrap();
        let clone = store.clone();
        let other = open_recovering(&path).unwrap();
        drop((store, other));
        let injected_open = || {
            let mut first = true;
            open_with(&path, true, |path| {
                if std::mem::take(&mut first) {
                    Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                        None,
                    )
                    .into())
                } else {
                    open_store(path)
                }
            })
        };
        assert!(matches!(
            injected_open(),
            Err(HistoryError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
        assert!(
            fs::read_dir(&root)
                .unwrap()
                .all(|entry| !entry.unwrap().path().is_dir())
        );
        drop(clone);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::recovering_open_defers_replacement_until_the_last_store_closes",
                "--nocapture",
            ])
            .env(CHILD_DATABASE, &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        assert!(
            (&mut stdout)
                .lines()
                .any(|line| line.unwrap().contains("history store is live"))
        );
        assert!(matches!(
            injected_open(),
            Err(HistoryError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
        assert!(
            fs::read_dir(&root)
                .unwrap()
                .all(|entry| !entry.unwrap().path().is_dir())
        );
        drop(stdin);
        std::io::copy(&mut stdout, &mut std::io::sink()).unwrap();
        assert!(child.wait().unwrap().success());
        injected_open().unwrap();
        assert!(
            fs::read_dir(&root)
                .unwrap()
                .any(|entry| entry.unwrap().path().is_dir())
        );
    }

    #[test]
    fn recovering_open_preserves_corrupt_history() {
        let root = temp_root("recovering_open_preserves_corrupt_history");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("history.sqlite3");
        let contents = b"not a history database";
        fs::write(&path, contents).unwrap();

        let _store = open_recovering(&path).unwrap();
        let backup = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_dir())
            .unwrap();
        assert_eq!(fs::read(backup.join("history.sqlite3")).unwrap(), contents);
    }

    #[cfg(unix)]
    #[test]
    fn recovering_open_rejects_a_fifo_without_a_reader() {
        let root = temp_root("recovering_open_rejects_fifo");
        let path = root.join("history.sqlite3");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let (send, receive) = std::sync::mpsc::channel();
        let fifo = path.clone();
        std::thread::spawn(move || {
            let _ = send.send(open_recovering(&fifo));
        });
        let result = receive.recv_timeout(Duration::from_secs(5));
        assert!(matches!(result.unwrap(), Err(HistoryError::Io(_))));
        let fifo_reader = rustix::fs::open(
            &path,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        assert!(matches!(
            open_recovering(&path),
            Err(HistoryError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData
        ));
        drop(fifo_reader);
        fs::remove_file(&path).unwrap();
        drop(open_recovering(&path).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn recovering_open_restricts_existing_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("recovering_open_restricts_existing_permissions");
        let path = root.join("history.sqlite3");
        drop(open(&path).unwrap());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let _store = open_recovering(&path).unwrap();
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn opening_history_preserves_existing_sqlite_locks() {
        const CHILD_DATABASE: &str = "TERM41_TEST_LOCKED_SQLITE_DATABASE";
        if let Some(path) = std::env::var_os(CHILD_DATABASE) {
            let conn = Connection::open(path).unwrap();
            conn.busy_timeout(Duration::ZERO).unwrap();
            let error = conn.execute_batch("BEGIN IMMEDIATE").unwrap_err();
            assert_eq!(error.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
            return;
        }

        let root = temp_root("opening_history_preserves_existing_sqlite_locks");
        let path = root.join("history.sqlite3");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = DELETE; BEGIN EXCLUSIVE")
            .unwrap();

        let Err(error) = open(&path) else {
            panic!("history open succeeded while an exclusive transaction was active");
        };
        assert!(error.is_busy(), "{error:?}");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::opening_history_preserves_existing_sqlite_locks",
            ])
            .env(CHILD_DATABASE, &path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        conn.execute_batch("ROLLBACK").unwrap();
        drop(conn);
        drop(open(&path).unwrap());
    }

    #[test]
    fn stores_and_reads_cwd_history_before_global_fallback() {
        let root = temp_root("stores_and_reads_cwd_history_before_global_fallback");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        let store = open(&root.join("history.sqlite3")).unwrap();

        store_at(&store, "global only", root.join("b"), 1);
        store_at(&store, "cwd first", root.join("a"), 2);

        let entries = recent_commands(&store, HistoryQuery::cwd(root.join("a"), 4)).unwrap();

        assert_eq!(
            entries
                .iter()
                .map(|entry| (&entry.command, entry.source))
                .collect::<Vec<_>>(),
            vec![
                (&"cwd first".to_owned(), HistoryEntrySource::Cwd),
                (
                    &"global only".to_owned(),
                    HistoryEntrySource::GlobalFallback
                ),
            ]
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn replay_history_backfills_single_line_entries_from_global_history() {
        let root = temp_root("replay_history_backfills_single_line_entries_from_global_history");
        let cwd = root.join("a");
        let other = root.join("b");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&other).unwrap();
        let store = open(&root.join("history.sqlite3")).unwrap();
        store_at(&store, "older global", other.clone(), 1);
        store_at(&store, "duplicate", other, 2);
        store_at(&store, "duplicate", cwd.clone(), 3);
        store_at(&store, "multi\nline", cwd.clone(), 4);
        store_at(&store, "with\ttab", cwd.clone(), 5);
        store_at(&store, "reject\x1b", cwd.clone(), 6);

        assert_eq!(
            commands(recent_commands(&store, HistoryQuery::cwd(&cwd, 2)).unwrap()),
            ["reject\x1b", "with\ttab"]
        );

        let entries = recent_commands_for_replay(
            &store,
            HistoryQuery::cwd(&cwd, 2),
            DirectoryKey::resolve(&cwd),
        )
        .unwrap();
        let entries: Vec<_> = entries
            .iter()
            .map(|entry| (entry.command.as_str(), entry.source))
            .collect();
        assert_eq!(
            entries,
            [
                ("with\ttab", HistoryEntrySource::Cwd),
                ("multi\nline", HistoryEntrySource::Cwd),
                ("duplicate", HistoryEntrySource::Cwd),
                ("older global", HistoryEntrySource::GlobalFallback),
            ]
        );
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_directories_keep_separate_history() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let root = temp_root("non_utf8_directories_keep_separate_history");
        let a = root.join(OsString::from_vec(vec![b'a', 0x80]));
        let b = root.join(OsString::from_vec(vec![b'a', 0x81]));
        assert_eq!(a.to_string_lossy(), b.to_string_lossy());
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let store = open(&root.join("history.sqlite3")).unwrap();
        store_at(&store, "first", a.clone(), 1);
        store_at(&store, "second", b.clone(), 2);

        for (cwd, expected) in [(&a, "first"), (&b, "second")] {
            let mut query = HistoryQuery::cwd(cwd.clone(), 10);
            query.include_global_fallback = false;
            assert_eq!(
                commands(recent_commands(&store, query.clone()).unwrap()),
                [expected]
            );
            assert_eq!(clear_cwd(&store, cwd).unwrap().deleted_rows, 2);
            assert!(recent_commands(&store, query).unwrap().is_empty());
        }
        assert!(all_commands(&store).unwrap().is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn history_deletion_labels_distinguish_existing_native_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let root = temp_root("history_deletion_labels");
        let database = root.join("history.sqlite3");
        let a = root.join(OsString::from_vec(b"dir-\x80".to_vec()));
        let b = root.join(OsString::from_vec(b"dir-\x81".to_vec()));
        {
            let store = open(&database).unwrap();
            store_at(&store, "same command", a, 1);
            store_at(&store, "same command", b, 2);
        }
        let store = open(&database).unwrap();
        let entries = all_commands(&store).unwrap();
        assert_eq!(entries[0].cwd, entries[1].cwd);
        assert!(entries[0].directory_label().ends_with(r"dir-\x81"));
        assert!(entries[1].directory_label().ends_with(r"dir-\x80"));
        delete_entries(&store, std::slice::from_ref(&entries[1].key)).unwrap();
        assert_eq!(all_commands(&store).unwrap(), entries[..1]);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn migrations_keep_legacy_ambiguous_keys_out_of_directory_deletion() {
        let root = temp_root("legacy_directory_keys");
        let regular = root.join("regular");
        let ambiguous = root.join("ambiguous\u{fffd}");
        fs::create_dir_all(&regular).unwrap();
        fs::create_dir_all(&ambiguous).unwrap();
        let path = root.join("history.sqlite3");
        let store = open(&path).unwrap();
        store_at(&store, "ordinary", regular.clone(), 1);
        store_at(&store, "ambiguous", ambiguous.clone(), 2);
        store
            .writer
            .lock()
            .execute_batch(
                "DROP INDEX commands_global_submission_order;
                 ALTER TABLE commands_by_cwd DROP COLUMN submission_order;
                 ALTER TABLE commands_global DROP COLUMN submission_order;
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        drop(store);

        let store = open(&path).unwrap();
        let cwd_only = |cwd| HistoryQuery {
            include_global_fallback: false,
            ..HistoryQuery::cwd(cwd, 10)
        };
        assert_eq!(
            commands(recent_commands(&store, cwd_only(regular)).unwrap()),
            ["ordinary"]
        );
        assert!(
            recent_commands(&store, cwd_only(ambiguous.clone()))
                .unwrap()
                .is_empty()
        );
        assert_eq!(clear_cwd(&store, &ambiguous).unwrap().deleted_rows, 0);
        let entries = all_commands(&store).unwrap();
        assert_eq!(stored_commands(&entries), ["ambiguous", "ordinary"]);
        assert_eq!(
            delete_entries(&store, &[entries[0].key.clone()])
                .unwrap()
                .deleted_rows,
            2
        );
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn reopening_schema_two_keeps_insertion_order_and_refreshes_legacy_repeats() {
        let root = temp_root("migrate_submission_order");
        let path = root.join("history.sqlite3");
        let cwd = root.join("cwd");
        let cwd_key = DirectoryKey::resolve(&cwd).0;
        let display = path_to_string(&cwd);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE commands_by_cwd (
                id INTEGER PRIMARY KEY, cwd_key TEXT NOT NULL, display_cwd TEXT NOT NULL,
                command TEXT NOT NULL, submitted_millis INTEGER NOT NULL
             );
             CREATE TABLE commands_global (
                id INTEGER PRIMARY KEY, cwd_key TEXT NOT NULL, display_cwd TEXT NOT NULL,
                command TEXT NOT NULL, submitted_millis INTEGER NOT NULL
             );
             PRAGMA user_version = 2;",
        )
        .unwrap();
        for (id, command, millis) in [(7, "old", 10_000), (8, "new", 5_000)] {
            conn.execute(
                "INSERT INTO commands_by_cwd VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, cwd_key, display, command, millis],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO commands_global VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id + 10, cwd_key, display, command, millis],
            )
            .unwrap();
        }
        drop(conn);

        let store = open(&path).unwrap();
        let global = HistoryQuery::cwd(root.join("other"), 2);
        let entries = recent_commands(&store, global.clone()).unwrap();
        assert_eq!(entries[0].submitted_at, UNIX_EPOCH + Duration::from_secs(5));
        assert_eq!(commands(entries), ["new", "old"]);
        assert_eq!(
            stored_commands(&all_commands(&store).unwrap()),
            ["new", "old"]
        );
        store_at(&store, "new", cwd, 1);
        let entries = recent_commands(&store, global).unwrap();
        assert_eq!(entries[0].submitted_at, UNIX_EPOCH + Duration::from_secs(1));
        assert_eq!(commands(entries), ["new", "old"]);
        let listed = all_commands(&store).unwrap();
        assert_eq!(stored_commands(&listed), ["new", "old"]);
        assert_eq!(
            delete_entries(&store, &[listed[0].key.clone()])
                .unwrap()
                .deleted_rows,
            2
        );
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_repeated_local_command_refreshes_global_recency_even_after_eviction() {
        for global_limit in [1, 10] {
            let root = temp_root("repeat_refreshes_global_recency");
            let store = open(&root.join("history.sqlite3")).unwrap();
            let retention = HistoryRetention {
                max_entries_per_cwd: 10,
                max_global_entries: global_limit,
            };
            for (command, dir, time) in [("alpha", "a", 3), ("beta", "b", 2), ("alpha", "a", 1)] {
                store_with_retention(&store, command, root.join(dir), time, retention);
            }
            let submitted_at = UNIX_EPOCH + Duration::from_secs(1);
            for dir in ["a", "c"] {
                let entries =
                    recent_commands(&store, HistoryQuery::cwd(root.join(dir), 10)).unwrap();
                assert_eq!(entries[0].command, "alpha");
                assert_eq!(entries[0].submitted_at, submitted_at);
            }
            let listed = all_commands(&store).unwrap();
            assert_eq!(stored_commands(&listed), ["alpha", "beta"]);
            assert_eq!(listed[0].submitted_at, submitted_at);

            store_with_retention(
                &store,
                "gamma",
                root.join("c"),
                0,
                HistoryRetention {
                    max_global_entries: 1,
                    ..retention
                },
            );
            let listed = all_commands(&store).unwrap();
            assert_eq!(stored_commands(&listed), ["gamma", "alpha", "beta"]);
            assert_eq!(listed[1].submitted_at, submitted_at);
            drop(store);
            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn retention_is_local_to_each_table() {
        let root = temp_root("retention_is_local_to_each_table");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        let store = open(&root.join("history.sqlite3")).unwrap();

        let retention = HistoryRetention {
            max_entries_per_cwd: 2,
            max_global_entries: 4,
        };
        for i in 0..4 {
            store_with_retention(&store, format!("a{i}"), root.join("a"), i, retention);
        }
        store_with_retention(&store, "b4", root.join("b"), 4, retention);

        let cwd_entries = recent_commands(
            &store,
            HistoryQuery {
                cwd: root.join("a"),
                limit: 10,
                include_global_fallback: false,
            },
        )
        .unwrap();
        let global_entries =
            recent_commands(&store, HistoryQuery::cwd(root.join("b"), 10)).unwrap();
        let local_with_fallback =
            recent_commands(&store, HistoryQuery::cwd(root.join("a"), 10)).unwrap();

        assert_eq!(commands(cwd_entries), ["a3", "a2"]);
        assert_eq!(commands(global_entries), ["b4", "a3", "a2", "a1"]);
        assert_eq!(commands(local_with_fallback), ["a3", "a2", "b4", "a1"]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn global_trim_counts_entries_across_gaps_in_row_ids() {
        let root = temp_root("global_trim_sparse_ids");
        let store = open(&root.join("history.sqlite3")).unwrap();
        for (time, command) in ["a", "b", "c", "d", "e"].into_iter().enumerate() {
            store_at(&store, command, root.clone(), time as u64);
        }
        {
            let mut conn = store.writer.lock();
            let tx = conn.transaction().unwrap();
            tx.execute(
                "DELETE FROM commands_global WHERE command IN ('b', 'd')",
                [],
            )
            .unwrap();
            assert_eq!(trim_global_table(&tx, usize::MAX).unwrap(), 0);
            assert_eq!(trim_global_table(&tx, 3).unwrap(), 0);
            assert_eq!(trim_global_table(&tx, 2).unwrap(), 1);
            tx.commit().unwrap();
        }
        let global = recent_commands(&store, HistoryQuery::cwd(root.join("unused"), 10)).unwrap();
        assert_eq!(commands(global), ["e", "c"]);
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn retention_trim_applies_to_inactive_directories_and_global_history() {
        let root = temp_root("retention_trim_inactive_directories");
        let path = root.join("history.sqlite3");
        let store = open(&path).unwrap();
        for (command, cwd, time) in [
            ("a1", "a", 10),
            ("b1", "b", 9),
            ("a2", "a", 8),
            ("b2", "b", 7),
            ("a3", "a", 6),
        ] {
            store_at(&store, command, root.join(cwd), time);
        }
        let retention = HistoryRetention {
            max_entries_per_cwd: 1,
            max_global_entries: 3,
        };
        assert_eq!(trim_to_retention(&store, retention).unwrap(), 5);
        assert_eq!(trim_to_retention(&store, retention).unwrap(), 0);
        drop(store);
        let store = open(&path).unwrap();
        for (cwd, expected) in [("a", "a3"), ("b", "b2")] {
            let entries = recent_commands(
                &store,
                HistoryQuery {
                    cwd: root.join(cwd),
                    limit: 10,
                    include_global_fallback: false,
                },
            )
            .unwrap();
            assert_eq!(commands(entries), [expected]);
        }
        let global = recent_commands(&store, HistoryQuery::cwd(root.join("unused"), 10)).unwrap();
        assert_eq!(commands(global), ["a3", "b2", "a2"]);
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn failed_global_trim_rolls_back_directory_trim() {
        let root = temp_root("retention_trim_rollback");
        let store = open(&root.join("history.sqlite3")).unwrap();
        store_at(&store, "older", root.clone(), 1);
        store_at(&store, "newer", root.clone(), 2);
        store
            .writer
            .lock()
            .execute_batch(
                "CREATE TRIGGER block_trim BEFORE DELETE ON commands_global
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
            )
            .unwrap();
        assert!(
            trim_to_retention(
                &store,
                HistoryRetention {
                    max_entries_per_cwd: 1,
                    max_global_entries: 1,
                },
            )
            .is_err()
        );
        let entries = recent_commands(
            &store,
            HistoryQuery {
                cwd: root.clone(),
                limit: 10,
                include_global_fallback: false,
            },
        )
        .unwrap();
        assert_eq!(commands(entries), ["newer", "older"]);
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn retention_preserves_the_latest_write_after_the_clock_moves_backward() {
        let root = temp_root("retention_clock_rollback");
        let database = root.join("history.sqlite3");
        let retention = HistoryRetention {
            max_entries_per_cwd: 2,
            max_global_entries: 2,
        };
        {
            let store = open(&database).unwrap();
            for (command, time) in [("oldest", 100), ("middle", 101), ("latest", 50)] {
                store_with_retention(&store, command, root.clone(), time, retention);
            }
        }

        let store = open(&database).unwrap();
        let other = root.join("other");
        for (cwd, source, include_global_fallback) in [
            (&root, HistoryEntrySource::Cwd, false),
            (&root, HistoryEntrySource::Cwd, true),
            (&other, HistoryEntrySource::GlobalFallback, true),
        ] {
            let query = HistoryQuery {
                cwd: cwd.clone(),
                limit: 10,
                include_global_fallback,
            };
            let entries = recent_commands(&store, query.clone()).unwrap();
            assert_eq!(
                entries[0].submitted_at,
                UNIX_EPOCH + Duration::from_secs(50)
            );
            assert_eq!(
                entries[1].submitted_at,
                UNIX_EPOCH + Duration::from_secs(101)
            );
            assert!(entries.iter().all(|entry| entry.source == source));
            assert_eq!(commands(entries), ["latest", "middle"]);
            assert_eq!(
                commands(recent_commands(&store, HistoryQuery { limit: 1, ..query }).unwrap()),
                ["latest"]
            );
        }
        assert_eq!(
            stored_commands(&all_commands(&store).unwrap()),
            ["latest", "middle"]
        );
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mixed_recall_prefers_the_directory_and_uses_newest_retained_copies() {
        let root = temp_root("mixed_recall_clock_rollback");
        let store = open(&root.join("history.sqlite3")).unwrap();
        let retention = HistoryRetention {
            max_entries_per_cwd: 1,
            ..HistoryRetention::default()
        };
        let cwd = root.join("current");
        let other = root.join("other");
        for (command, dir, time) in [
            ("shared", &other, 100),
            ("shared", &cwd, 90),
            ("local", &cwd, 80),
            ("fallback", &other, 70),
            ("shared", &other, 60),
            ("local", &other, 50),
        ] {
            store_with_retention(&store, command, dir.clone(), time, retention);
        }
        let entries = recent_commands_in_directory(
            &store,
            HistoryQuery::cwd(&cwd, 3),
            DirectoryKey::resolve(&cwd),
        )
        .unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| (
                    entry.command.as_str(),
                    &entry.cwd,
                    entry.source,
                    entry.submitted_at
                ))
                .collect::<Vec<_>>(),
            [
                (
                    "local",
                    &cwd,
                    HistoryEntrySource::Cwd,
                    UNIX_EPOCH + Duration::from_secs(80)
                ),
                (
                    "shared",
                    &other,
                    HistoryEntrySource::GlobalFallback,
                    UNIX_EPOCH + Duration::from_secs(60)
                ),
                (
                    "fallback",
                    &other,
                    HistoryEntrySource::GlobalFallback,
                    UNIX_EPOCH + Duration::from_secs(70)
                ),
            ]
        );
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn repeating_a_command_replaces_only_its_latest_occurrence() {
        let root = temp_root("repeat_same_timestamp");
        let store = open(&root.join("history.sqlite3")).unwrap();
        for (command, time) in [("alpha", 100), ("beta", 90), ("alpha", 100), ("alpha", 80)] {
            store_at(&store, command, root.clone(), time);
        }
        let entries = recent_commands(&store, HistoryQuery::cwd(&root, 2)).unwrap();
        assert_eq!(
            entries[0].submitted_at,
            UNIX_EPOCH + Duration::from_secs(80)
        );
        assert_eq!(commands(entries), ["alpha", "beta"]);
        let listed = all_commands(&store).unwrap();
        assert_eq!(stored_commands(&listed), ["alpha", "beta"]);
        assert_eq!(listed[0].submitted_at, UNIX_EPOCH + Duration::from_secs(80));
        // The two distinct runs of "alpha" each keep one row per table.
        assert_eq!(
            delete_entries(&store, &[listed[0].key.clone()])
                .unwrap()
                .deleted_rows,
            4
        );
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn repeating_the_newest_entry_applies_a_smaller_directory_limit() {
        let root = temp_root("repeat_trims_directory");
        let store = open(&root.join("history.sqlite3")).unwrap();
        for index in 0..6 {
            store_at(&store, format!("command {index}"), root.clone(), index);
        }
        store_with_retention(
            &store,
            "command 5",
            root.clone(),
            6,
            HistoryRetention {
                max_entries_per_cwd: 2,
                ..HistoryRetention::default()
            },
        );
        let entries = recent_commands(
            &store,
            HistoryQuery {
                cwd: root.clone(),
                limit: 20,
                include_global_fallback: false,
            },
        )
        .unwrap();
        assert_eq!(commands(entries), ["command 5", "command 4"]);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn filters_empty_and_leading_space_commands() {
        let root = temp_root("filters_empty_and_leading_space_commands");
        fs::create_dir_all(root.join("a")).unwrap();
        let store = open(&root.join("history.sqlite3")).unwrap();

        store_at(&store, "  ", root.join("a"), 1);
        store_at(&store, " secret", root.join("a"), 2);
        store_at(&store, "visible", root.join("a"), 3);

        let entries = recent_commands(&store, HistoryQuery::cwd(root.join("a"), 10)).unwrap();

        assert_eq!(commands(entries), ["visible"]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn multiple_store_handles_can_use_the_same_database() {
        let root = temp_root("multiple_store_handles_can_use_the_same_database");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        let db_path = root.join("history.sqlite3");
        let first = open(&db_path).unwrap();
        let second = open(&db_path).unwrap();

        store_at(&first, "from first", root.join("a"), 1);
        store_at(&second, "from second", root.join("b"), 2);

        let entries = recent_commands(&first, HistoryQuery::cwd(root.join("a"), 10)).unwrap();

        assert_eq!(commands(entries), ["from first", "from second"]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn all_commands_returns_persistent_entries_in_recent_order() {
        let root = temp_root("all_commands_returns_persistent_entries_in_recent_order");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        let store = open(&root.join("history.sqlite3")).unwrap();

        store_at(&store, "first", root.join("a"), 1);
        store_at(&store, "second", root.join("b"), 2);

        let entries = all_commands(&store).unwrap();

        assert_eq!(stored_commands(&entries), ["second", "first"]);
        assert_eq!(entries[0].cwd, root.join("b"));
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn deletion_list_keeps_the_latest_directory_spelling_after_global_trimming() {
        let root = temp_root("latest_directory_spelling");
        let cwd = root.join("real");
        let alias = root.join("alias");
        fs::create_dir_all(&cwd).unwrap();
        std::os::unix::fs::symlink(&cwd, &alias).unwrap();
        let store = open(&root.join("history.sqlite3")).unwrap();
        store_at(&store, "pwd", cwd.clone(), 1);
        store_at(&store, "pwd", alias.clone(), 2);
        assert_eq!(all_commands(&store).unwrap()[0].cwd, alias);
        let newer = root.join("newer");
        fs::create_dir(&newer).unwrap();
        store_with_retention(
            &store,
            "newer",
            newer,
            3,
            HistoryRetention {
                max_global_entries: 1,
                ..HistoryRetention::default()
            },
        );
        let entries = all_commands(&store).unwrap();
        let entry = entries.iter().find(|entry| entry.command == "pwd").unwrap();
        assert_eq!(entry.cwd, alias);
        delete_entries(&store, std::slice::from_ref(&entry.key)).unwrap();
        assert_eq!(stored_commands(&all_commands(&store).unwrap()), ["newer"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_writers_save_all_commands() {
        let root = temp_root("concurrent_writers_save_all_commands");
        let db_path = root.join("history.sqlite3");
        let first = open(&db_path).unwrap();
        let second = open(&db_path).unwrap();
        // Give a descheduled writer time to release SQLite's write lock. This
        // test checks that both writers save every command under contention.
        for store in [&first, &second] {
            store
                .writer
                .lock()
                .busy_timeout(Duration::from_secs(5))
                .unwrap();
        }
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for (writer_id, store) in [(0, &first), (1, &second)] {
                let (cwd, barrier) = (&root, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    for i in 0..50 {
                        store_at(
                            store,
                            format!("writer {writer_id}, command {i}"),
                            cwd.clone(),
                            i,
                        );
                    }
                });
            }
        });
        assert_eq!(all_commands(&first).unwrap().len(), 100);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn deletion_lists_directory_only_entries_once_per_key() {
        let root = temp_root("deletion_lists_directory_only_entries_once_per_key");
        let other = root.join("other");
        fs::create_dir_all(&other).unwrap();
        let store = open(&root.join("history.sqlite3")).unwrap();
        let retention = HistoryRetention {
            max_global_entries: 1,
            ..HistoryRetention::default()
        };
        store_with_retention(&store, "shared", root.clone(), 1, retention);
        store_with_retention(&store, "different", root.clone(), 2, retention);
        store_with_retention(&store, "shared", root.clone(), 3, retention);
        store_with_retention(&store, "shared", other.clone(), 4, retention);

        let entries = all_commands(&store).unwrap();
        assert_eq!(stored_commands(&entries), ["shared", "shared", "different"]);
        assert_eq!(entries[0].cwd, other);
        assert_eq!(entries[1].cwd, root);
        assert_eq!(entries[1].submitted_at, UNIX_EPOCH + Duration::from_secs(3));
        let keys = std::slice::from_ref(&entries[1].key);
        let first = delete_entries(&store, keys).unwrap();
        assert_eq!(first.deleted_rows, 2);
        assert_eq!(first.deleted_entries, 1);
        let other_store = open(&root.join("history.sqlite3")).unwrap();
        assert_eq!(
            delete_entries(&other_store, keys).unwrap().deleted_entries,
            0
        );
        assert_eq!(
            stored_commands(&all_commands(&store).unwrap()),
            ["shared", "different"]
        );
        drop(other_store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn incompatible_schema_does_not_change_database_journal_mode() {
        let root = temp_root("incompatible_schema");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("history.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection.pragma_update(None, "user_version", 99).unwrap();
        let journal_mode = |connection: &Connection| {
            connection
                .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
                .unwrap()
        };
        assert_eq!(journal_mode(&connection), "delete");
        drop(connection);
        assert!(matches!(
            open(&path),
            Err(HistoryError::UnsupportedSchema(99))
        ));
        let connection = Connection::open(path).unwrap();
        assert_eq!(journal_mode(&connection), "delete");
        assert_eq!(
            connection
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            99
        );
        drop(connection);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reopening_current_schema_does_not_change_another_stores_data_version() {
        let root = temp_root("reopen_data_version");
        let path = root.join("history.sqlite3");
        let store = open(&path).unwrap();
        let version = external_data_version(&store).unwrap();

        let other = open(&path).unwrap();
        assert_eq!(external_data_version(&store).unwrap(), version);

        store_at(&other, "new command", root.clone(), 1);
        assert_ne!(external_data_version(&store).unwrap(), version);
        drop(other);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clear_all_removes_cwd_and_global_history() {
        let root = temp_root("clear_all_removes_cwd_and_global_history");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        let store = open(&root.join("history.sqlite3")).unwrap();

        store_at(&store, "first", root.join("a"), 1);
        store_at(&store, "second", root.join("b"), 2);

        let outcome = clear_all(&store).unwrap();
        assert_eq!(outcome.deleted_rows, 4);
        assert!(outcome.cleanup_error.is_none());

        assert!(all_commands(&store).unwrap().is_empty());
        assert!(
            recent_commands(&store, HistoryQuery::cwd(root.join("a"), 10))
                .unwrap()
                .is_empty()
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn clear_all_reports_cleanup_failure_after_committing() {
        let root = temp_root("clear_all_cleanup_failed");
        fs::create_dir_all(&root).unwrap();
        let store = open(&root.join("history.sqlite3")).unwrap();
        store_at(&store, "one", root.clone(), 1);
        let outcome = delete_with_cleanup(&store, delete_all_rows, |conn| {
            conn.execute_batch("VACUUM nonexistent_schema")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(outcome.deleted_rows, 2);
        assert!(outcome.cleanup_error.is_some());
        assert!(all_commands(&store).unwrap().is_empty());
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scoped_deletions_report_a_busy_checkpoint_after_committing() {
        let root = temp_root("scoped_deletions_checkpoint_busy");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        let db = root.join("history.sqlite3");
        let store = open(&db).unwrap();
        store_at(&store, "first", root.join("a"), 1);
        store_at(&store, "second", root.join("b"), 2);
        let key = all_commands(&store).unwrap()[0].key.clone();
        store.writer.lock().busy_timeout(Duration::ZERO).unwrap();

        let mut reader = Connection::open(&db).unwrap();
        let read = reader.transaction().unwrap();
        let count: u32 = read
            .query_row("SELECT count(*) FROM commands_global", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
        for outcome in [
            clear_cwd(&store, &root.join("a")),
            delete_entries(&store, &[key]),
        ] {
            let outcome = outcome.unwrap();
            assert_eq!(outcome.deleted_rows, 2);
            assert!(outcome.cleanup_error.is_some());
        }
        assert!(all_commands(&store).unwrap().is_empty());
        drop(read);
        drop(reader);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clear_cwd_removes_directory_entries_from_cwd_and_global_tables() {
        let root = temp_root("clear_cwd_removes_directory_entries_from_cwd_and_global_tables");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        let store = open(&root.join("history.sqlite3")).unwrap();

        store_at(&store, "a command", root.join("a"), 1);
        store_at(&store, "b command", root.join("b"), 2);

        clear_cwd(&store, &root.join("a")).unwrap();

        assert_eq!(
            stored_commands(&all_commands(&store).unwrap()),
            ["b command"]
        );
        assert_eq!(
            commands(recent_commands(&store, HistoryQuery::cwd(root.join("a"), 10)).unwrap()),
            ["b command"]
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn delete_entries_removes_matching_commands_only() {
        let root = temp_root("delete_entries_removes_matching_commands_only");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        let store = open(&root.join("history.sqlite3")).unwrap();

        store_at(&store, "remove me", root.join("a"), 1);
        store_at(&store, "keep me", root.join("b"), 2);
        let entries = all_commands(&store).unwrap();
        let remove_key = entries
            .iter()
            .find(|entry| entry.command == "remove me")
            .unwrap()
            .key
            .clone();

        delete_entries(&store, &[remove_key]).unwrap();

        assert_eq!(stored_commands(&all_commands(&store).unwrap()), ["keep me"]);
        assert_eq!(
            commands(recent_commands(&store, HistoryQuery::cwd(root.join("a"), 10)).unwrap()),
            ["keep me"]
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn bulk_delete_uses_exact_keys_on_existing_schema_three() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        const MATCHES: usize = 1_024;
        let root = temp_root("bulk_delete");
        let path = root.join("history.sqlite3");
        let store = open(&path).unwrap();
        let cwd = resolve_cwd(&root.join("a"));
        let other = resolve_cwd(&root.join("b"));
        {
            let mut conn = store.writer.lock();
            conn.execute_batch(
                "DROP INDEX IF EXISTS commands_by_cwd_entry_key;
                 DROP INDEX IF EXISTS commands_global_entry_key;",
            )
            .unwrap();
            let tx = conn.transaction().unwrap();
            for i in 0..MATCHES {
                let command = format!("echo match {i}");
                let order = i as i64 + 1;
                insert_cwd_record(&tx, &cwd, &command, order, order).unwrap();
                insert_global_record(&tx, &cwd, &command, order, order).unwrap();
            }
            insert_cwd_record(&tx, &other, "echo match 0", 0, MATCHES as i64 + 1).unwrap();
            insert_global_record(&tx, &other, "echo match 0", 0, MATCHES as i64 + 1).unwrap();
            tx.commit().unwrap();
        }
        drop(store);

        let store = open(&path).unwrap();
        let entries = all_commands(&store).unwrap();
        let keys: Vec<_> = entries[1..].iter().map(|entry| entry.key.clone()).collect();
        let callbacks = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&callbacks);
        {
            let mut conn = store.writer.lock();
            let version: u32 = conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, 3);
            conn.progress_handler(
                100,
                Some(move || {
                    count.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        }
        let outcome = delete_entries(&store, &keys).unwrap();
        assert_eq!(outcome.deleted_rows, 2 * MATCHES);
        assert_eq!(outcome.deleted_entries, MATCHES);
        assert!(outcome.cleanup_error.is_none());
        assert_eq!(all_commands(&store).unwrap(), entries[..1]);
        // A table scan per key exceeds this VM work budget even on a fast
        // machine.
        let callbacks = callbacks.load(Ordering::Relaxed);
        assert!(callbacks < 2_000, "{callbacks} SQLite progress callbacks");
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    fn store_at(
        store: &HistoryStore,
        command: impl Into<String>,
        cwd: PathBuf,
        seconds: u64,
    ) {
        store_with_retention(store, command, cwd, seconds, HistoryRetention::default());
    }

    fn store_with_retention(
        store: &HistoryStore,
        command: impl Into<String>,
        cwd: PathBuf,
        seconds: u64,
        retention: HistoryRetention,
    ) {
        store_command(
            store,
            StoreCommandRequest {
                command: command.into(),
                cwd,
                submitted_at: UNIX_EPOCH + Duration::from_secs(seconds),
                retention,
                ignore_leading_space: true,
            },
        )
        .unwrap();
    }

    fn commands(entries: Vec<HistoryEntry>) -> Vec<String> {
        entries.into_iter().map(|entry| entry.command).collect()
    }

    fn stored_commands(entries: &[StoredHistoryEntry]) -> Vec<String> {
        entries.iter().map(|entry| entry.command.clone()).collect()
    }

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("term41-history41-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }
}
