//! Shared access to official catalogue records staged in SQLite.

use std::collections::HashSet;

use rusqlite::Connection;
use serde::de::DeserializeOwned;

use crate::error::{AppError, AppResult};

pub(crate) fn catalogue_error(table: &str, reason: &str) -> AppError {
    AppError::Message(format!("[SDE] {table}: {reason}"))
}

pub(crate) fn read_records<T: DeserializeOwned>(
    conn: &Connection,
    table: &'static str,
    identity: impl Fn(&T) -> i64,
    mut visit: impl FnMut(T) -> AppResult<()>,
) -> AppResult<()> {
    let mut stmt = conn.prepare(
        "SELECT record_id, data FROM sde_records WHERE table_name = ?1 ORDER BY record_id",
    )?;
    let mut rows = stmt.query([table])?;
    let mut found = false;
    while let Some(row) = rows.next()? {
        found = true;
        let id: i64 = row.get(0)?;
        let payload = row
            .get_ref(1)?
            .as_str()
            .map_err(|_| catalogue_error(table, "record payload is not valid text"))?;
        if !payload.trim_start().starts_with('{') {
            return Err(catalogue_error(
                table,
                "record payload must be a JSON object",
            ));
        }
        let record: T = serde_json::from_str(payload)
            .map_err(|_| catalogue_error(table, "record does not match the catalogue schema"))?;
        if !(0..=i64::from(i32::MAX)).contains(&id) || id != identity(&record) {
            return Err(catalogue_error(table, "invalid record identity"));
        }
        visit(record)?;
    }
    if !found {
        return Err(catalogue_error(table, "catalogue table is empty"));
    }
    Ok(())
}

pub(crate) fn record_ids(conn: &Connection, table: &'static str) -> AppResult<HashSet<i64>> {
    let mut stmt = conn.prepare("SELECT record_id FROM sde_records WHERE table_name = ?1")?;
    let rows = stmt.query_map([table], |row| row.get(0))?;
    let ids = rows.collect::<Result<HashSet<i64>, _>>()?;
    if ids.is_empty() {
        return Err(catalogue_error(table, "catalogue table is empty"));
    }
    if ids.iter().any(|id| !(0..=i64::from(i32::MAX)).contains(id)) {
        return Err(catalogue_error(table, "invalid record identity"));
    }
    Ok(ids)
}

#[cfg(test)]
pub(crate) fn test_records(rows: &[(&str, i64, &str)]) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE sde_records (
            table_name TEXT NOT NULL,
            record_id INTEGER NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY(table_name, record_id)
        ) WITHOUT ROWID;",
    )
    .unwrap();
    for &(table, id, data) in rows {
        conn.execute(
            "INSERT INTO sde_records VALUES (?1, ?2, ?3)",
            (table, id, data),
        )
        .unwrap();
    }
    conn
}
