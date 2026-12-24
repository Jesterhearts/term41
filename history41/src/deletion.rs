use std::path::Path;

use rusqlite::Connection;
use rusqlite::Transaction;
use rusqlite::params;

use crate::DirectoryKey;
use crate::HistoryEntryKey;
use crate::HistoryError;
use crate::HistoryStore;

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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::HistoryQuery;
    use crate::all_commands;
    use crate::insert_command_records;
    use crate::open;
    use crate::recent_commands;
    use crate::resolve_cwd;
    use crate::tests::commands;
    use crate::tests::store_at;
    use crate::tests::stored_commands;
    use crate::tests::temp_root;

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
                 DROP INDEX IF EXISTS commands_global_entry_key;
                 DROP INDEX IF EXISTS commands_by_cwd_entry_listing_order;
                 DROP INDEX IF EXISTS commands_global_entry_listing_order;",
            )
            .unwrap();
            let tx = conn.transaction().unwrap();
            for i in 0..MATCHES {
                let command = format!("echo match {i}");
                let order = i as i64 + 1;
                insert_command_records(&tx, &cwd, &command, order, order).unwrap();
            }
            insert_command_records(&tx, &other, "echo match 0", 0, MATCHES as i64 + 1).unwrap();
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
}
