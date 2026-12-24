#![forbid(unsafe_code)]

//! Durable command-history storage for term41.
//!
//! This crate owns the database schema and synchronous store/query operations.
//! Callers decide how to schedule those operations.

mod database;
mod deletion;
mod listing;

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

pub use database::open;
pub use database::open_recovering;
pub use deletion::DeletionOutcome;
pub use deletion::clear_all;
pub use deletion::clear_all_with_cleanup_cancel;
pub use deletion::clear_cwd;
pub use deletion::clear_directory;
pub use deletion::delete_entries;
pub use listing::visit_command_pages;
use parking_lot::Mutex;
use rusqlite::Connection;
use rusqlite::ErrorCode;
use rusqlite::OptionalExtension;
use rusqlite::Transaction;
use rusqlite::TransactionBehavior;
use rusqlite::params;
use tether_map::LinkedHashMap;
use utils41::replay_retention::RetentionCount;
use utils41::replay_retention::RetentionLimit;

const MILLIS_PER_SEC: u64 = 1_000;
const DEFAULT_MAX_ENTRIES_PER_CWD: usize = 200;
const DEFAULT_MAX_GLOBAL_ENTRIES: usize = 4_000;
const STORE_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(10), Duration::from_millis(25)];

type HistoryEntryMap = LinkedHashMap<String, HistoryEntry>;

#[derive(Debug, Clone)]
pub struct HistoryStore {
    reader: Arc<Mutex<Connection>>,
    writer: Arc<Mutex<Connection>>,
    database: Arc<database::DatabaseFile>,
    _live_lock: Arc<database::HeldLock>,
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
    cwd_key: Arc<str>,
    command: Arc<str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryEntrySource {
    Cwd,
    GlobalFallback,
}

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("history I/O error: {0}")]
    Io(std::io::Error),
    #[error("history database error: {0}")]
    Database(rusqlite::Error),
    #[error("history writer is busy")]
    WriterBusy,
    #[error("history timestamp out of SQLite INTEGER range: {0}")]
    TimestampOutOfRange(u64),
    #[error("unsupported history schema version {0}")]
    UnsupportedSchema(u32),
}

impl HistoryError {
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::WriterBusy)
            || matches!(self, Self::Database(error)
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
    for delay in STORE_RETRY_DELAYS {
        match store_command_attempt(store, &request, &key, true) {
            Err(error) if error.is_busy() => std::thread::sleep(delay),
            result => return result,
        }
    }
    store_command_attempt(store, &request, &key, true)
}

/// Try to store a command without waiting for the writer lock or SQLite
/// write contention to clear.
/// Returns `Ok(false)` if the command is excluded by the history settings.
pub fn try_store_command_if_allowed(
    store: &HistoryStore,
    request: &StoreCommandRequest,
    key: &DirectoryKey,
) -> Result<bool, HistoryError> {
    store_command_attempt(store, request, key, false)
}

fn store_command_attempt(
    store: &HistoryStore,
    request: &StoreCommandRequest,
    key: &DirectoryKey,
    wait_for_contention: bool,
) -> Result<bool, HistoryError> {
    if should_skip_command(request) {
        return Ok(false);
    }

    let cwd = ResolvedCwd {
        key: key.0.clone(),
        display: path_to_string(&request.cwd),
    };
    let submitted_at_millis = system_time_to_millis(request.submitted_at);
    let submitted_at_sql = millis_to_sql(submitted_at_millis)?;
    if wait_for_contention {
        let mut conn = store.writer.lock();
        store_command_once(&mut conn, request, &cwd, submitted_at_sql)?;
    } else {
        let mut conn = store.writer.try_lock().ok_or(HistoryError::WriterBusy)?;
        // Other operations on this connection still use its configured timeout.
        let timeout: u32 = conn.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
        conn.busy_timeout(Duration::ZERO)?;
        let result = store_command_once(&mut conn, request, &cwd, submitted_at_sql);
        conn.busy_timeout(Duration::from_millis(u64::from(timeout)))?;
        result?;
    }
    Ok(true)
}

fn store_command_once(
    conn: &mut Connection,
    request: &StoreCommandRequest,
    cwd: &ResolvedCwd,
    submitted_at_sql: i64,
) -> Result<(), HistoryError> {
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
    insert_command_records(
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
    let limit = RetentionLimit::all(query.limit);
    recent_commands_matching(store, query, key, limit)
}

/// Return the newest replayable commands, with enough older single-line entries
/// to fill the same limit when multiline replay is unavailable.
pub fn recent_commands_for_replay(
    store: &HistoryStore,
    query: HistoryQuery,
    key: DirectoryKey,
) -> Result<Vec<HistoryEntry>, HistoryError> {
    let limit = RetentionLimit::replay(query.limit);
    recent_commands_matching(store, query, key, limit)
}

fn recent_commands_matching(
    store: &HistoryStore,
    query: HistoryQuery,
    key: DirectoryKey,
    limit: RetentionLimit,
) -> Result<Vec<HistoryEntry>, HistoryError> {
    if query.limit == 0 {
        return Ok(Vec::new());
    }

    let mut conn = store.reader.lock();
    let transaction = conn.transaction()?;
    let mut recent = RecentCommands {
        entries: HistoryEntryMap::with_capacity(query.limit.min(1024)),
        limit,
        count: limit.count(),
    };
    append_recent_cwd_entries(&transaction, &key.0, &mut recent)?;
    if query.include_global_fallback && !recent.count.is_full() {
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
    list_commands(store, usize::MAX)
}

const COMMAND_LIST_SQL: &str = "\
    SELECT cwd_key, display_cwd, command, submitted_millis, submission_order, id,
           0 AS source_order
    FROM commands_global
    UNION ALL
    SELECT cwd_key, display_cwd, command, submitted_millis, submission_order, id,
           1 AS source_order
    FROM commands_by_cwd
    ORDER BY submission_order DESC, id DESC, source_order";

/// List up to `limit` distinct directory and command pairs, newest first.
pub fn list_commands(
    store: &HistoryStore,
    limit: usize,
) -> Result<Vec<StoredHistoryEntry>, HistoryError> {
    if limit == 0 {
        return Ok(Vec::new());
    }

    let conn = store.reader.lock();
    // SQLite merges the listing-order indexes so a limited query can stop
    // without sorting or reading the remaining entries.
    let mut stmt = conn.prepare(COMMAND_LIST_SQL)?;
    let mut rows = stmt.query([])?;
    let mut seen = HashMap::<Arc<str>, HashSet<Arc<str>>>::new();
    let mut out = Vec::new();
    // Read keys from SQLite's row buffer so duplicate rows need no allocations.
    while let Some(row) = rows.next()? {
        let cwd_key = stored_text(row, 0)?;
        let command = stored_text(row, 2)?;
        let cwd_key = if let Some((key, commands)) = seen.get_key_value(cwd_key) {
            if commands.contains(command) {
                continue;
            }
            Arc::clone(key)
        } else {
            Arc::from(cwd_key)
        };
        let command_key = Arc::<str>::from(command);
        seen.entry(Arc::clone(&cwd_key))
            .or_default()
            .insert(Arc::clone(&command_key));

        out.push(stored_history_entry(
            row,
            command,
            HistoryEntryKey {
                cwd_key,
                command: command_key,
            },
        )?);
        if out.len() == limit {
            break;
        }
    }
    Ok(out)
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

fn insert_command_records(
    tx: &Transaction<'_>,
    cwd: &ResolvedCwd,
    command: &str,
    submitted_millis: i64,
    submission_order: i64,
) -> Result<(), HistoryError> {
    let values = params![
        cwd.key,
        cwd.display,
        command,
        submitted_millis,
        submission_order
    ];
    tx.execute(
        "\
        INSERT INTO commands_by_cwd (cwd_key, display_cwd, command, submitted_millis, \
         submission_order)
        VALUES (?1, ?2, ?3, ?4, ?5)
        ",
        values,
    )?;
    tx.execute(
        "\
        INSERT INTO commands_global (cwd_key, display_cwd, command, submitted_millis, \
         submission_order)
        VALUES (?1, ?2, ?3, ?4, ?5)
        ",
        values,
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
    limit: RetentionLimit,
    count: RetentionCount,
}

impl RecentCommands {
    fn append(
        &mut self,
        rows: impl Iterator<Item = rusqlite::Result<HistoryEntry>>,
    ) -> Result<(), HistoryError> {
        for row in rows {
            let entry = row?;
            let Some(kind) = self.limit.classify(&entry.command) else {
                continue;
            };
            if !self.count.needs(kind) || self.entries.get(&entry.command).is_some() {
                continue;
            }
            self.count.record(kind);
            self.entries.insert(entry.command.clone(), entry);
            if self.count.is_full() {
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

fn stored_text<'row>(
    row: &'row rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<&'row str> {
    let value = row.get_ref(column)?;
    value.as_str().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, value.data_type(), Box::new(error))
    })
}

fn stored_history_entry(
    row: &rusqlite::Row<'_>,
    command: &str,
    key: HistoryEntryKey,
) -> rusqlite::Result<StoredHistoryEntry> {
    let display_cwd: String = row.get(1)?;
    let submitted_millis: i64 = row.get(3)?;
    Ok(StoredHistoryEntry {
        command: command.to_owned(),
        cwd: PathBuf::from(display_cwd),
        submitted_at: sql_millis_to_system_time(submitted_millis),
        key,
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

    #[test]
    fn limited_listing_stops_after_distinct_entries_across_many_directories() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        const DIRECTORIES: i64 = 1_024;
        let root = temp_root("limited_listing_many_directories");
        let store = open(&root.join("history.sqlite3")).unwrap();
        {
            let mut conn = store.writer.lock();
            let tx = conn.transaction().unwrap();
            for directory in 0..DIRECTORIES {
                let cwd = resolve_cwd(&root.join(directory.to_string()));
                insert_command_records(&tx, &cwd, "pwd", directory, directory * 2 + 1).unwrap();
                insert_command_records(&tx, &cwd, "pwd", directory, directory * 2 + 2).unwrap();
            }
            tx.execute(
                "DELETE FROM commands_global WHERE id < ?1",
                [DIRECTORIES * 2],
            )
            .unwrap();
            tx.commit().unwrap();
        }

        let callbacks = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&callbacks);
        store
            .reader
            .lock()
            .progress_handler(
                100,
                Some(move || {
                    count.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        assert!(list_commands(&store, 0).unwrap().is_empty());
        let preview = list_commands(&store, 10).unwrap();
        // A query that sorts the entire directory table exceeds this budget.
        let callbacks = callbacks.load(Ordering::Relaxed);
        assert!(callbacks < 20, "{callbacks} SQLite progress callbacks");
        assert_eq!(preview.len(), 10);
        for (entry, directory) in preview.iter().zip((0..DIRECTORIES).rev()) {
            assert_eq!(entry.cwd, root.join(directory.to_string()));
            assert_eq!(entry.command, "pwd");
        }
        let all = all_commands(&store).unwrap();
        assert_eq!(all.len(), DIRECTORIES as usize);
        assert_eq!(preview, all[..10]);
        let (send, receive) = std::sync::mpsc::channel();
        let reader = store.reader.lock();
        let scanned = std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut entries = Vec::new();
                visit_command_pages(&store, |page| {
                    assert!(page.len() <= 256);
                    entries.extend(page);
                })
                .unwrap();
                send.send(entries).unwrap();
            });
            let scanned = receive.recv_timeout(Duration::from_secs(5));
            drop(reader);
            scanned
        });
        assert_eq!(scanned.unwrap(), all);
        let outcome = delete_entries(&store, std::slice::from_ref(&preview[0].key)).unwrap();
        assert_eq!(outcome.deleted_rows, 3);
        assert_eq!(list_commands(&store, 9).unwrap(), preview[1..]);
        drop(store);
        fs::remove_dir_all(root).unwrap();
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
    fn single_attempt_write_reports_busy_and_preserves_the_connection_timeout() {
        let root = temp_root("single_attempt_write");
        let path = root.join("history.sqlite3");
        let store = open(&path).unwrap();
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        store
            .writer
            .lock()
            .busy_timeout(Duration::from_secs(10))
            .unwrap();
        let mut request = StoreCommandRequest {
            command: " private".into(),
            cwd: root.clone(),
            ..Default::default()
        };
        let key = DirectoryKey::resolve(&root);
        assert!(!try_store_command_if_allowed(&store, &request, &key).unwrap());
        request.command = "visible".into();
        let started = std::time::Instant::now();
        assert!(
            try_store_command_if_allowed(&store, &request, &key)
                .unwrap_err()
                .is_busy()
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        let timeout: u32 = store
            .writer
            .lock()
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap();
        assert_eq!(timeout, 10000);
        assert!(all_commands(&store).unwrap().is_empty());

        other.execute_batch("COMMIT").unwrap();
        assert!(try_store_command_if_allowed(&store, &request, &key).unwrap());
        assert_eq!(stored_commands(&all_commands(&store).unwrap()), ["visible"]);
        drop(other);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn single_attempt_write_reports_contention_from_a_cloned_store() {
        let root = temp_root("single_attempt_writer_lock");
        let store = open(&root.join("history.sqlite3")).unwrap();
        let other = store.clone();
        let mut request = StoreCommandRequest {
            command: "visible".into(),
            cwd: root.clone(),
            ..Default::default()
        };
        let key = DirectoryKey::resolve(&root);
        let (send, receive) = std::sync::mpsc::channel();
        let writer = store.writer.lock();
        let busy = std::thread::scope(|scope| {
            scope.spawn(|| {
                send.send(try_store_command_if_allowed(&other, &request, &key))
                    .unwrap();
            });
            let busy = receive.recv_timeout(Duration::from_secs(5));
            drop(writer);
            busy
        });
        assert!(busy.unwrap().unwrap_err().is_busy());
        assert!(all_commands(&store).unwrap().is_empty());
        {
            let _writer = store.writer.lock();
            request.command = " private".into();
            assert!(!try_store_command_if_allowed(&other, &request, &key).unwrap());
        }
        request.command = "visible".into();
        assert!(try_store_command_if_allowed(&other, &request, &key).unwrap());
        assert_eq!(stored_commands(&all_commands(&store).unwrap()), ["visible"]);
        drop(other);
        drop(store);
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

    pub(super) fn store_at(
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

    pub(super) fn commands(entries: Vec<HistoryEntry>) -> Vec<String> {
        entries.into_iter().map(|entry| entry.command).collect()
    }

    pub(super) fn stored_commands(entries: &[StoredHistoryEntry]) -> Vec<String> {
        entries.iter().map(|entry| entry.command.clone()).collect()
    }

    pub(super) fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("term41-history41-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }
}
