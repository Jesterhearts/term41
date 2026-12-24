use std::cmp::Reverse;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use rusqlite::OptionalExtension;
use rusqlite::Statement;
use rusqlite::params;

use crate::HistoryEntryKey;
use crate::HistoryError;
use crate::HistoryStore;
use crate::StoredHistoryEntry;
use crate::database::open_scan_reader;
use crate::sql_millis_to_system_time;

const SCAN_PAGE_SIZE: usize = 256;

// In newest-first order: numbered rows, larger IDs, then global before cwd.
type RowOrder = (Option<i64>, i64, Reverse<u8>);

/// Visit distinct history entries newest first, in fixed-size pages from one
/// database snapshot. This scan uses its own reader connection and fails if
/// the store's path no longer refers to the original database.
pub fn visit_command_pages(
    store: &HistoryStore,
    mut visit: impl FnMut(Vec<StoredHistoryEntry>),
) -> Result<(), HistoryError> {
    let mut conn = open_scan_reader(&store.database)?;
    let tx = conn.transaction()?;
    let mut listing = tx.prepare(COMMAND_LIST_SQL)?;
    let mut latest_global = tx.prepare(
        "SELECT submission_order, id FROM commands_global WHERE cwd_key = ?1 AND command = ?2
         ORDER BY submission_order DESC, id DESC LIMIT 1",
    )?;
    let mut latest_cwd = tx.prepare(
        "SELECT submission_order, id FROM commands_by_cwd WHERE cwd_key = ?1 AND command = ?2
         ORDER BY submission_order DESC, id DESC LIMIT 1",
    )?;
    let mut rows = listing.query([])?;
    let mut page = Vec::with_capacity(SCAN_PAGE_SIZE);
    while let Some(row) = rows.next()? {
        let cwd_key = stored_text(row, 0)?;
        let command = stored_text(row, 2)?;
        let order = (row.get(4)?, row.get(5)?, Reverse(row.get(6)?));
        // Indexed per-key lookups recognize duplicates across page boundaries
        // without keeping a set of every key visited.
        let newest = latest_order(&mut latest_global, cwd_key, command, 0)?.max(latest_order(
            &mut latest_cwd,
            cwd_key,
            command,
            1,
        )?);
        if newest != Some(order) {
            continue;
        }
        let key = HistoryEntryKey {
            cwd_key: cwd_key.into(),
            command: command.into(),
        };
        page.push(stored_history_entry(row, command, key)?);
        if page.len() == SCAN_PAGE_SIZE {
            visit(std::mem::replace(
                &mut page,
                Vec::with_capacity(SCAN_PAGE_SIZE),
            ));
        }
    }
    if !page.is_empty() {
        visit(page);
    }
    Ok(())
}

fn latest_order(
    stmt: &mut Statement<'_>,
    cwd_key: &str,
    command: &str,
    source_order: u8,
) -> rusqlite::Result<Option<RowOrder>> {
    stmt.query_row(params![cwd_key, command], |row| {
        Ok((row.get(0)?, row.get(1)?, Reverse(source_order)))
    })
    .optional()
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
