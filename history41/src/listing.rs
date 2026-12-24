use std::cmp::Reverse;

use rusqlite::OptionalExtension;
use rusqlite::Statement;
use rusqlite::params;

use crate::COMMAND_LIST_SQL;
use crate::HistoryEntryKey;
use crate::HistoryError;
use crate::HistoryStore;
use crate::StoredHistoryEntry;
use crate::database::open_scan_reader;
use crate::stored_history_entry;
use crate::stored_text;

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
