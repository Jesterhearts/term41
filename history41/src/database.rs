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
use rusqlite::Transaction;
use rusqlite::TransactionBehavior;
#[cfg(any(unix, windows))]
use utils41::FileIdentity;

use crate::HistoryError;
use crate::HistoryStore;

pub(super) const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(250);

pub(super) struct ZeroBusyTimeout<'a> {
    connection: &'a mut Connection,
    previous_timeout: Duration,
}

impl<'a> ZeroBusyTimeout<'a> {
    pub(super) fn new(connection: &'a mut Connection) -> rusqlite::Result<Self> {
        let previous_millis: u32 =
            connection.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
        let previous_timeout = Duration::from_millis(u64::from(previous_millis));
        connection.busy_timeout(Duration::ZERO)?;
        Ok(Self {
            connection,
            previous_timeout,
        })
    }

    pub(super) fn connection(&mut self) -> &mut Connection {
        self.connection
    }
}

impl Drop for ZeroBusyTimeout<'_> {
    fn drop(&mut self) {
        // SQLite's built-in busy handler always accepts a timeout.
        let _ = self.connection.busy_timeout(self.previous_timeout);
    }
}

#[derive(Debug)]
pub(super) struct DatabaseFile {
    path: PathBuf,
    target: DatabaseTarget,
}

#[derive(Debug, PartialEq, Eq)]
struct DatabaseTarget {
    resolved_path: PathBuf,
    #[cfg(any(unix, windows))]
    identity: FileIdentity,
}

#[derive(Debug)]
pub(super) struct HeldLock(fs::File);

impl Drop for HeldLock {
    fn drop(&mut self) {
        // On Unix a child between fork and exec can briefly inherit this
        // descriptor. Release ownership even if that copy is still open.
        let _ = self.0.unlock();
    }
}

pub fn open(path: &Path) -> Result<HistoryStore, HistoryError> {
    open_with_recovery(path, false)
}

struct ExclusiveLiveLock<'a> {
    lock: &'a HeldLock,
    released: bool,
}

impl<'a> ExclusiveLiveLock<'a> {
    fn try_acquire(lock: &'a HeldLock) -> std::io::Result<Self> {
        try_lock_result(lock.0.try_lock())?;
        Ok(Self {
            lock,
            released: false,
        })
    }

    fn release(mut self) -> std::io::Result<()> {
        self.released = true;
        self.lock.0.unlock()
    }
}

impl Drop for ExclusiveLiveLock<'_> {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.lock.0.unlock();
        }
    }
}

fn open_store(
    database: &DatabaseFile,
    live_lock: Option<&HeldLock>,
) -> Result<(Connection, Connection), HistoryError> {
    let writer = open_connection(database)?;
    initialize_schema(&writer, live_lock)?;
    let reader = open_scan_reader(database)?;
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
/// On Unix, restrict access to the supplied path's parent directory and the
/// database file. Call this only for a dedicated directory owned by the
/// application. Returns a `WouldBlock` I/O error if another process is opening
/// the database, or if recovery or schema migration is needed while another
/// store is still using it.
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
    mut open_store: impl FnMut(
        &DatabaseFile,
        Option<&HeldLock>,
    ) -> Result<(Connection, Connection), HistoryError>,
) -> Result<HistoryStore, HistoryError> {
    prepare_parent(path, recover)?;
    let path = std::path::absolute(path)?;
    let resolved = resolve_database_path(&path)?;
    // SQLite opens the resolved file and names its sidecars after it.
    let open_lock = lock_file(&resolved, ".open.lock")?;
    if recover {
        try_lock_result(open_lock.try_lock())?;
    } else {
        open_lock.lock()?;
    }
    let _open_lock = HeldLock(open_lock);
    let live_lock = HeldLock(lock_file(&resolved, ".live.lock")?);
    let mut database = prepare_database(&path, &resolved)?;
    // The open lock prevents another opener from acquiring a shared lock
    // between quarantine or destructive migration and taking our lifetime lock.
    let (reader, writer) = match open_store(&database, Some(&live_lock)) {
        Err(HistoryError::Database(rusqlite::Error::SqliteFailure(error, _)))
            if recover
                && matches!(
                    error.code,
                    ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase
                ) =>
        {
            let exclusive = ExclusiveLiveLock::try_acquire(&live_lock)?;
            verify_database_file(&database)?;
            quarantine_database(&resolved)?;
            database = prepare_database(&path, &resolved)?;
            let connections = open_store(&database, None)?;
            exclusive.release()?;
            connections
        }
        result => result?,
    };
    try_lock_result(live_lock.0.try_lock_shared())?;
    Ok(HistoryStore {
        reader: Arc::new(Mutex::new(reader)),
        writer: Arc::new(Mutex::new(writer)),
        database: Arc::new(database),
        _live_lock: Arc::new(live_lock),
    })
}

fn resolve_database_path(path: &Path) -> std::io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(_) => fs::canonicalize(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
            let name = path.file_name().ok_or(std::io::ErrorKind::InvalidInput)?;
            Ok(fs::canonicalize(parent)?.join(name))
        }
        Err(error) => Err(error),
    }
}

fn prepare_database(
    path: &Path,
    resolved: &Path,
) -> Result<DatabaseFile, HistoryError> {
    create_private_database(resolved)?;
    let database = DatabaseFile {
        path: path.to_owned(),
        target: database_target(path)?,
    };
    if database.target.resolved_path != resolved {
        return Err(database_file_changed(&database));
    }
    Ok(database)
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

fn create_private_database(path: &Path) -> Result<(), HistoryError> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    // Closing a descriptor for an existing database releases this process's
    // POSIX record locks on the inode, including locks held by SQLite.
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    match options.open(path) {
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
    #[cfg(unix)]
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

fn database_target(path: &Path) -> std::io::Result<DatabaseTarget> {
    let resolved_path = fs::canonicalize(path)?;
    Ok(DatabaseTarget {
        #[cfg(any(unix, windows))]
        identity: FileIdentity::read(&resolved_path)?,
        resolved_path,
    })
}

fn verify_database_file(database: &DatabaseFile) -> Result<(), HistoryError> {
    if database_target(&database.path)? != database.target {
        return Err(database_file_changed(database));
    }
    Ok(())
}

fn database_file_changed(database: &DatabaseFile) -> HistoryError {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("history database file changed: {}", database.path.display()),
    )
    .into()
}

fn open_database_connection(
    database: &DatabaseFile,
    access: OpenFlags,
) -> Result<Connection, HistoryError> {
    verify_database_file(database)?;
    let flags = access | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let conn = Connection::open_with_flags(&database.target.resolved_path, flags)?;
    // Check the connection as well as the path: a rename can race SQLite's
    // open.
    #[cfg(unix)]
    {
        let mut moved = 0;
        conn.file_control(
            Some(rusqlite::MAIN_DB),
            rusqlite::FileControl::HasMoved(&mut moved),
        )?;
        if moved != 0 {
            return Err(database_file_changed(database));
        }
    }
    verify_database_file(database)?;
    conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    Ok(conn)
}

fn open_connection(database: &DatabaseFile) -> Result<Connection, HistoryError> {
    let conn = open_database_connection(database, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.execute_batch(
        "\
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        PRAGMA secure_delete = ON;
        ",
    )?;
    Ok(conn)
}

pub(super) fn open_scan_reader(database: &DatabaseFile) -> Result<Connection, HistoryError> {
    open_database_connection(database, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

fn initialize_schema(
    conn: &Connection,
    live_lock: Option<&HeldLock>,
) -> Result<(), HistoryError> {
    const SCHEMA_VERSION: u32 = 4;
    let version = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(HistoryError::UnsupportedSchema(version));
    }
    if version == SCHEMA_VERSION && schema_ready(conn)? {
        return Ok(());
    }
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let version = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(HistoryError::UnsupportedSchema(version));
    }
    if version == SCHEMA_VERSION && schema_ready(&transaction)? {
        transaction.commit()?;
        return Ok(());
    }
    let has_legacy_tables = version < SCHEMA_VERSION
        && (table_exists(&transaction, "commands_by_cwd")?
            || table_exists(&transaction, "commands_global")?);
    // Dropping the legacy tables breaks older running stores that still hold a
    // shared lifetime lock. Defer the migration until no other store is active.
    let exclusive = if has_legacy_tables {
        live_lock.map(ExclusiveLiveLock::try_acquire).transpose()?
    } else {
        None
    };
    if has_legacy_tables {
        migrate_to_v4(&transaction, version)?;
    }
    ensure_commands_schema(&transaction)?;
    // Recalculate after both migration and v4 schema repair so a recreated
    // `history_meta` table or row reflects existing global entries.
    transaction.execute(
        "UPDATE history_meta
         SET global_count = (SELECT count(*) FROM commands WHERE in_global = 1)
         WHERE id = 1",
        [],
    )?;
    if version < SCHEMA_VERSION {
        // Rewriting the same version changes data_version on other connections.
        transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    transaction.commit()?;
    conn.execute_batch("PRAGMA journal_mode = WAL;")?;
    if let Some(exclusive) = exclusive {
        exclusive.release()?;
    }
    Ok(())
}

fn ensure_commands_schema(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "\
        CREATE TABLE IF NOT EXISTS commands (
            id INTEGER PRIMARY KEY,
            cwd_key TEXT NOT NULL,
            display_cwd TEXT NOT NULL,
            command TEXT NOT NULL,
            submitted_millis INTEGER NOT NULL,
            in_cwd INTEGER NOT NULL DEFAULT 1,
            in_global INTEGER NOT NULL DEFAULT 1
        );

        CREATE TABLE IF NOT EXISTS history_meta (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            global_count INTEGER NOT NULL
        );

        INSERT OR IGNORE INTO history_meta (id, global_count) VALUES (1, 0);

        CREATE INDEX IF NOT EXISTS commands_cwd_recent
            ON commands (cwd_key, id DESC)
            WHERE in_cwd = 1;

        CREATE INDEX IF NOT EXISTS commands_global_recent
            ON commands (id DESC)
            WHERE in_global = 1;

        CREATE INDEX IF NOT EXISTS commands_entry_key
            ON commands (cwd_key, command, id DESC);

        CREATE INDEX IF NOT EXISTS commands_orphaned
            ON commands (id)
            WHERE in_cwd = 0 AND in_global = 0;

        CREATE TRIGGER IF NOT EXISTS commands_global_count_insert
        AFTER INSERT ON commands
        WHEN NEW.in_global = 1
        BEGIN
            UPDATE history_meta SET global_count = global_count + 1 WHERE id = 1;
        END;

        CREATE TRIGGER IF NOT EXISTS commands_global_count_delete
        AFTER DELETE ON commands
        WHEN OLD.in_global = 1
        BEGIN
            UPDATE history_meta SET global_count = global_count - 1 WHERE id = 1;
        END;

        CREATE TRIGGER IF NOT EXISTS commands_global_count_update
        AFTER UPDATE OF in_global ON commands
        WHEN OLD.in_global != NEW.in_global
        BEGIN
            UPDATE history_meta
            SET global_count = global_count + (NEW.in_global - OLD.in_global)
            WHERE id = 1;
        END;
        ",
    )
}

fn table_exists(
    tx: &Transaction<'_>,
    name: &str,
) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
}

fn migrate_to_v4(
    tx: &Transaction<'_>,
    version: u32,
) -> rusqlite::Result<()> {
    let has_cwd = table_exists(tx, "commands_by_cwd")?;
    let has_global = table_exists(tx, "commands_global")?;
    if !has_cwd && !has_global {
        return Ok(());
    }
    tx.execute_batch(
        "\
        CREATE TABLE IF NOT EXISTS commands_by_cwd (
            id INTEGER PRIMARY KEY,
            cwd_key TEXT NOT NULL,
            display_cwd TEXT NOT NULL,
            command TEXT NOT NULL,
            submitted_millis INTEGER NOT NULL
        );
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
        tx.execute_batch(
            "UPDATE commands_by_cwd SET cwd_key = char(0) || 'legacy:' || cwd_key
                 WHERE instr(cwd_key, char(65533)) > 0 OR instr(cwd_key, char(0)) > 0;
             UPDATE commands_global SET cwd_key = char(0) || 'legacy:' || cwd_key
                 WHERE instr(cwd_key, char(65533)) > 0 OR instr(cwd_key, char(0)) > 0;",
        )?;
    }
    if version < 3 {
        tx.execute_batch(
            "ALTER TABLE commands_by_cwd ADD COLUMN submission_order INTEGER;
             ALTER TABLE commands_global ADD COLUMN submission_order INTEGER;",
        )?;
    }

    tx.execute_batch(
        "\
        CREATE TABLE IF NOT EXISTS commands (
            id INTEGER PRIMARY KEY,
            cwd_key TEXT NOT NULL,
            display_cwd TEXT NOT NULL,
            command TEXT NOT NULL,
            submitted_millis INTEGER NOT NULL,
            in_cwd INTEGER NOT NULL DEFAULT 1,
            in_global INTEGER NOT NULL DEFAULT 1
        );

        -- Legacy v1/v2 rows have no shared submission_order and their two
        -- tables have independent rowids (which can wrap/reuse independently
        -- after deletions). Keep each legacy scope's exact id order by copying
        -- directory rows and global rows separately before numbered v3 rows.
        INSERT INTO commands (cwd_key, display_cwd, command, submitted_millis, in_cwd, in_global)
        SELECT cwd_key, display_cwd, command, submitted_millis, 1, 0
        FROM commands_by_cwd
        WHERE submission_order IS NULL
        ORDER BY id ASC;

        INSERT INTO commands (cwd_key, display_cwd, command, submitted_millis, in_cwd, in_global)
        SELECT cwd_key, display_cwd, command, submitted_millis, 0, 1
        FROM commands_global
        WHERE submission_order IS NULL
        ORDER BY id ASC;

        -- Numbered v3 rows share a unique submission_order across both tables.
        -- Merge them with UNION ALL + GROUP BY for O(N log N) migration.
        INSERT INTO commands (cwd_key, display_cwd, command, submitted_millis, in_cwd, in_global)
        SELECT
            cwd_key,
            display_cwd,
            command,
            submitted_millis,
            max(in_cwd),
            max(in_global)
        FROM (
            SELECT submission_order, cwd_key, display_cwd, command, submitted_millis,
                   0 AS in_cwd, 1 AS in_global
            FROM commands_global
            WHERE submission_order IS NOT NULL
            UNION ALL
            SELECT submission_order, cwd_key, display_cwd, command, submitted_millis,
                   1 AS in_cwd, 0 AS in_global
            FROM commands_by_cwd
            WHERE submission_order IS NOT NULL
        )
        GROUP BY submission_order
        ORDER BY submission_order ASC;

        DROP TABLE commands_by_cwd;
        DROP TABLE commands_global;
        ",
    )
}

fn schema_ready(conn: &Connection) -> rusqlite::Result<bool> {
    let journal_mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if journal_mode != "wal" {
        return Ok(false);
    }
    let objects_ready: bool = conn.query_row(
        "SELECT count(*) FILTER (WHERE type = 'index' AND name IN (
             'commands_cwd_recent', 'commands_global_recent',
             'commands_entry_key', 'commands_orphaned'
         )) = 4
         AND count(*) FILTER (WHERE type = 'trigger' AND name IN (
             'commands_global_count_insert', 'commands_global_count_delete',
             'commands_global_count_update'
         )) = 3
         AND count(*) FILTER (WHERE type = 'table' AND name = 'history_meta') = 1
         AND count(*) FILTER (WHERE type = 'table' AND name IN (
             'commands_by_cwd', 'commands_global'
         )) = 0 FROM sqlite_master",
        [],
        |row| row.get(0),
    )?;
    if !objects_ready {
        return Ok(false);
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM history_meta WHERE id = 1)",
        [],
        |row| row.get(0),
    )
}

#[cfg(test)]
mod tests {
    use rusqlite::params;

    use super::*;

    #[test]
    fn zero_busy_timeout_restores_the_configured_timeout_after_unwind() {
        let mut connection = Connection::open_in_memory().unwrap();
        let configured_timeout = Duration::from_secs(10);
        connection.busy_timeout(configured_timeout).unwrap();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut guard = ZeroBusyTimeout::new(&mut connection).unwrap();
            let timeout: u32 = guard
                .connection()
                .pragma_query_value(None, "busy_timeout", |row| row.get(0))
                .unwrap();
            assert_eq!(timeout, 0);
            std::panic::panic_any("interrupt write");
        }));
        assert_eq!(
            unwound.unwrap_err().downcast_ref::<&str>(),
            Some(&"interrupt write")
        );
        let timeout: u32 = connection
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap();
        assert_eq!(
            Duration::from_millis(u64::from(timeout)),
            configured_timeout
        );
    }

    use crate::DirectoryKey;
    use crate::HistoryQuery;
    use crate::all_commands;
    use crate::clear_cwd;
    use crate::delete_entries;
    use crate::external_data_version;
    use crate::path_to_string;
    use crate::recent_commands;
    use crate::tests::commands;
    use crate::tests::store_at;
    use crate::tests::stored_commands;
    use crate::tests::temp_root;
    #[cfg(unix)]
    use crate::visit_command_pages;

    #[test]
    fn initialized_store_opens_with_a_read_only_reader_while_a_writer_is_active() {
        let root = temp_root("open_initialized_store_with_active_writer");
        let path = root.join("history.sqlite3");
        let store = open(&path).unwrap();
        let mut writer = store.writer.lock();
        let writing = writer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();

        let reopened = open(&path).unwrap();
        assert!(
            reopened
                .reader
                .lock()
                .is_readonly(rusqlite::MAIN_DB)
                .unwrap()
        );
        assert!(all_commands(&reopened).unwrap().is_empty());

        drop(reopened);
        drop(writing);
        drop(writer);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn command_pages_reject_a_retargeted_symlink() {
        use std::os::unix::fs::symlink;

        let root = temp_root("scan_retargeted_symlink");
        let path = root.join("history.sqlite3");
        let original = root.join("original.sqlite3");
        let replacement = root.join("replacement.sqlite3");
        drop(open(&original).unwrap());
        symlink(&original, &path).unwrap();
        let store = open(&path).unwrap();
        populate_overlapping_databases(&store, &replacement, &root);

        fs::remove_file(&path).unwrap();
        symlink(&replacement, &path).unwrap();
        assert_scan_rejects_replacement(&store);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn command_pages_reject_a_replacement_at_the_same_path() {
        let root = temp_root("scan_replaced_database");
        let path = root.join("history.sqlite3");
        let replacement = root.join("replacement.sqlite3");
        let store = open(&path).unwrap();
        populate_overlapping_databases(&store, &replacement, &root);

        fs::rename(&replacement, &path).unwrap();
        assert_scan_rejects_replacement(&store);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    fn populate_overlapping_databases(
        store: &HistoryStore,
        replacement: &Path,
        cwd: &Path,
    ) {
        let other = open(replacement).unwrap();
        store_at(store, "shared", cwd.to_owned(), 1);
        store_at(&other, "shared", cwd.to_owned(), 1);
        store_at(store, "original only", cwd.to_owned(), 2);
        store_at(&other, "replacement only", cwd.to_owned(), 2);
        assert_eq!(
            all_commands(store).unwrap()[1].key,
            all_commands(&other).unwrap()[1].key
        );
        let mut scanned = Vec::new();
        visit_command_pages(store, |page| scanned.extend(page)).unwrap();
        assert_eq!(scanned, all_commands(store).unwrap());
    }

    #[cfg(unix)]
    fn assert_scan_rejects_replacement(store: &HistoryStore) {
        let result = visit_command_pages(store, |_| panic!("visited a page after replacement"));
        assert!(matches!(
            result,
            Err(HistoryError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData
        ));
    }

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
            open_with(&path, true, |database, live_lock| {
                if std::mem::take(&mut first) {
                    Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                        None,
                    )
                    .into())
                } else {
                    open_store(database, live_lock)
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
                "database::tests::recovering_open_defers_replacement_until_the_last_store_closes",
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
    fn recovering_open_uses_the_target_of_a_relative_symlink() {
        use std::os::unix::fs::symlink;

        let root = temp_root("recovering_open_relative_symlink");
        let target = root.join("history.sqlite3");
        let alias_dir = root.join("aliases");
        fs::create_dir(&alias_dir).unwrap();
        let alias = alias_dir.join("alias.sqlite3");
        let link_target = Path::new("../history.sqlite3");
        let store = open(&target).unwrap();
        store_at(&store, "shared command", root.clone(), 1);
        symlink(link_target, &alias).unwrap();

        let other = open_recovering(&alias).unwrap();
        assert_eq!(
            stored_commands(&all_commands(&other).unwrap()),
            ["shared command"]
        );
        drop(other);
        let result = open_with(&alias, true, |_, _| {
            Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                None,
            )
            .into())
        });
        assert!(matches!(
            result,
            Err(HistoryError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
        drop(store);

        let contents = b"not a history database";
        fs::write(&target, contents).unwrap();
        let store = open_recovering(&alias).unwrap();
        assert!(all_commands(&store).unwrap().is_empty());
        assert!(all_commands(&open(&target).unwrap()).unwrap().is_empty());
        assert_eq!(fs::read_link(&alias).unwrap(), link_target);
        assert_eq!(fs::read_dir(&alias_dir).unwrap().count(), 1);
        let backup = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_dir() && path != &alias_dir)
            .unwrap();
        assert_eq!(fs::read(backup.join("history.sqlite3")).unwrap(), contents);
        drop(store);
        fs::remove_dir_all(root).unwrap();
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
                "database::tests::opening_history_preserves_existing_sqlite_locks",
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
    fn migrations_keep_legacy_ambiguous_keys_out_of_directory_deletion() {
        let root = temp_root("legacy_directory_keys");
        let regular = root.join("regular");
        let ambiguous = root.join("ambiguous\u{fffd}");
        fs::create_dir_all(&regular).unwrap();
        fs::create_dir_all(&ambiguous).unwrap();
        let path = root.join("history.sqlite3");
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
             PRAGMA user_version = 1;",
        )
        .unwrap();
        for (id, cwd, command, millis) in [
            (1, &regular, "ordinary", 1_000),
            (2, &ambiguous, "ambiguous", 2_000),
        ] {
            let key = path_to_string(cwd);
            conn.execute(
                "INSERT INTO commands_by_cwd VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, key, key, command, millis],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO commands_global VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, key, key, command, millis],
            )
            .unwrap();
        }
        drop(conn);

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
                .deleted_entries,
            1
        );
        assert_eq!(
            stored_commands(&all_commands(&store).unwrap()),
            ["ordinary"]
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
        crate::store_command(
            &store,
            crate::StoreCommandRequest {
                command: "new".into(),
                cwd,
                submitted_at: UNIX_EPOCH + Duration::from_secs(1),
                retention: crate::HistoryRetention {
                    max_entries_per_cwd: 10,
                    max_global_entries: 2,
                },
                ignore_leading_space: true,
            },
        )
        .unwrap();
        let entries = recent_commands(&store, global).unwrap();
        assert_eq!(entries[0].submitted_at, UNIX_EPOCH + Duration::from_secs(1));
        assert_eq!(commands(entries), ["new", "old"]);
        let listed = all_commands(&store).unwrap();
        assert_eq!(stored_commands(&listed), ["new", "old"]);
        assert_eq!(
            delete_entries(&store, &[listed[0].key.clone()])
                .unwrap()
                .deleted_rows,
            1
        );
        assert_eq!(stored_commands(&all_commands(&store).unwrap()), ["old"]);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn repairing_schema_four_rebuilds_the_global_count() {
        for (name, damage_sql) in [
            ("missing_table", "DROP TABLE history_meta;"),
            ("missing_row", "DELETE FROM history_meta;"),
        ] {
            let root = temp_root(&format!("repair_v4_global_count_{name}"));
            let path = root.join("history.sqlite3");
            let store = open(&path).unwrap();
            store_at(&store, "first", root.clone(), 1);
            store_at(&store, "second", root.clone(), 2);
            store.writer.lock().execute_batch(damage_sql).unwrap();
            drop(store);

            let store = open(&path).unwrap();
            crate::store_command(
                &store,
                crate::StoreCommandRequest {
                    command: "third".into(),
                    cwd: root.clone(),
                    submitted_at: UNIX_EPOCH + Duration::from_secs(3),
                    retention: crate::HistoryRetention {
                        max_entries_per_cwd: 10,
                        max_global_entries: 2,
                    },
                    ignore_leading_space: true,
                },
            )
            .unwrap();
            let global =
                recent_commands(&store, HistoryQuery::cwd(root.join("other"), 10)).unwrap();
            assert_eq!(commands(global), ["third", "second"]);
            drop(store);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn destructive_migration_defers_while_another_store_holds_the_live_lock() {
        let root = temp_root("defer_v3_migration");
        let path = root.join("history.sqlite3");
        let cwd = root.join("cwd");
        fs::create_dir_all(&cwd).unwrap();
        let cwd_key = DirectoryKey::resolve(&cwd).0;
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE commands_by_cwd (
                id INTEGER PRIMARY KEY, cwd_key TEXT NOT NULL, display_cwd TEXT NOT NULL,
                command TEXT NOT NULL, submitted_millis INTEGER NOT NULL,
                submission_order INTEGER
             );
             CREATE TABLE commands_global (
                id INTEGER PRIMARY KEY, cwd_key TEXT NOT NULL, display_cwd TEXT NOT NULL,
                command TEXT NOT NULL, submitted_millis INTEGER NOT NULL,
                submission_order INTEGER
             );
             PRAGMA user_version = 3;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO commands_by_cwd VALUES (1, ?1, ?2, 'from-v3', 1000, 1)",
            params![cwd_key, path_to_string(&cwd)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO commands_global VALUES (1, ?1, ?2, 'from-v3', 1000, 1)",
            params![cwd_key, path_to_string(&cwd)],
        )
        .unwrap();
        drop(conn);

        let resolved = resolve_database_path(&std::path::absolute(&path).unwrap()).unwrap();
        let older_live_lock = HeldLock(lock_file(&resolved, ".live.lock").unwrap());
        older_live_lock.0.lock_shared().unwrap();

        for result in [open(&path), open_recovering(&path)] {
            assert!(matches!(
                result,
                Err(HistoryError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock
            ));
        }
        let conn = Connection::open(&path).unwrap();
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 3);
        let legacy_count: i64 = conn
            .query_row("SELECT count(*) FROM commands_by_cwd", [], |row| row.get(0))
            .unwrap();
        assert_eq!(legacy_count, 1);
        drop(conn);

        drop(older_live_lock);
        let store = open(&path).unwrap();
        assert_eq!(stored_commands(&all_commands(&store).unwrap()), ["from-v3"]);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_migration_preserves_directory_order_when_global_ids_reused() {
        let root = temp_root("migrate_legacy_reused_global_id");
        let path = root.join("history.sqlite3");
        let cwd = root.join("cwd");
        fs::create_dir_all(&cwd).unwrap();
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
        // Simulate global retention = 1 reusing rowid 1 for C while C has id 3
        // in commands_by_cwd.
        for (id, command, millis) in [(1, "A", 1_000), (2, "B", 2_000), (3, "C", 3_000)] {
            conn.execute(
                "INSERT INTO commands_by_cwd VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, cwd_key, display, command, millis],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO commands_global VALUES (1, ?1, ?2, 'C', 3000)",
            params![cwd_key, display],
        )
        .unwrap();
        drop(conn);

        let store = open(&path).unwrap();
        let local = recent_commands(
            &store,
            HistoryQuery {
                cwd: cwd.clone(),
                limit: 10,
                include_global_fallback: false,
            },
        )
        .unwrap();
        assert_eq!(commands(local), ["C", "B", "A"]);
        let global = recent_commands(&store, HistoryQuery::cwd(root.join("other"), 10)).unwrap();
        assert_eq!(commands(global), ["C"]);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn migrating_schema_three_preserves_independent_cwd_and_global_membership() {
        let root = temp_root("migrate_v3_to_v4");
        let path = root.join("history.sqlite3");
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let a_key = DirectoryKey::resolve(&a).0;
        let b_key = DirectoryKey::resolve(&b).0;
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE commands_by_cwd (
                id INTEGER PRIMARY KEY, cwd_key TEXT NOT NULL, display_cwd TEXT NOT NULL,
                command TEXT NOT NULL, submitted_millis INTEGER NOT NULL,
                submission_order INTEGER
             );
             CREATE TABLE commands_global (
                id INTEGER PRIMARY KEY, cwd_key TEXT NOT NULL, display_cwd TEXT NOT NULL,
                command TEXT NOT NULL, submitted_millis INTEGER NOT NULL,
                submission_order INTEGER
             );
             PRAGMA user_version = 3;",
        )
        .unwrap();
        // order 1: cwd-only (evicted from global)
        conn.execute(
            "INSERT INTO commands_by_cwd VALUES (1, ?1, ?2, 'cwd-only', 1000, 1)",
            params![a_key, path_to_string(&a)],
        )
        .unwrap();
        // order 2: global-only (evicted from cwd)
        conn.execute(
            "INSERT INTO commands_global VALUES (1, ?1, ?2, 'global-only', 2000, 2)",
            params![a_key, path_to_string(&a)],
        )
        .unwrap();
        // order 3: in both tables
        conn.execute(
            "INSERT INTO commands_by_cwd VALUES (2, ?1, ?2, 'both', 3000, 3)",
            params![b_key, path_to_string(&b)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO commands_global VALUES (2, ?1, ?2, 'both', 3000, 3)",
            params![b_key, path_to_string(&b)],
        )
        .unwrap();
        drop(conn);

        let store = open(&path).unwrap();
        let a_local = recent_commands(
            &store,
            HistoryQuery {
                cwd: a.clone(),
                limit: 10,
                include_global_fallback: false,
            },
        )
        .unwrap();
        assert_eq!(commands(a_local), ["cwd-only"]);
        let b_with_fallback = recent_commands(&store, HistoryQuery::cwd(&b, 10)).unwrap();
        assert_eq!(commands(b_with_fallback), ["both", "global-only"]);
        assert_eq!(
            stored_commands(&all_commands(&store).unwrap()),
            ["both", "global-only", "cwd-only"]
        );
        drop(store);
        fs::remove_dir_all(root).unwrap();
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
}
