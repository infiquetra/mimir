//! Build an isolated candidate on a worker connection. The temporary view
//! exposes newly downloaded and retained tables as one complete release.
//! Only the final copy and the matching metadata take the live write lock.

use super::{
    download::{Body, RELEASE_LIMIT, TABLE_LIMIT},
    official::TABLES,
    *,
};
use crate::sde::reference::ReferenceData;
use rusqlite::{params, Connection, TransactionBehavior};
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Read},
};

pub(super) const ROW_LIMIT: usize = 256 * 1024;
const CORE: [&str; 3] = ["types", "mapSolarSystems", "mapStargates"];

pub(super) fn stamp(conn: &Connection, build: i64, etag: Option<&str>) -> AppResult<()> {
    set(conn, "build_number", &build.to_string())?;
    set(conn, "synced_at", &now_unix().to_string())?;
    if let Some(tag) = etag {
        set(conn, "etag", tag)?;
    }
    Ok(())
}

fn set(conn: &Connection, key: &str, value: &str) -> AppResult<()> {
    conn.execute(
        "INSERT INTO sde_meta(key,value) VALUES(?1,?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [key, value],
    )?;
    Ok(())
}

pub(crate) fn checked(conn: &Connection) -> AppResult<()> {
    set(conn, "checked_at", &now_unix().to_string())
}

fn stage_file(
    conn: &Connection,
    name: &str,
    id_key: &str,
    body: Body,
    remaining: &mut usize,
) -> AppResult<()> {
    let mut insert = conn.prepare("INSERT INTO temp.pending_sde VALUES(?1,?2,?3)")?;
    let mut stream = BufReader::new(body.reader()?);
    let mut line = String::new();
    let mut bytes = 0;
    let mut rows = 0;
    let limit = TABLE_LIMIT.min(*remaining);
    loop {
        line.clear();
        let n = stream
            .by_ref()
            .take(ROW_LIMIT as u64 + 1)
            .read_line(&mut line)
            .map_err(|_| error(&format!("{name} corrupt or incomplete compressed data")))?;
        if n == 0 {
            break;
        }
        bytes += n;
        if n > ROW_LIMIT || bytes > limit || rows >= 600_000 {
            return Err(error(&format!("{name} decoded table too large")));
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|_| error(&format!("{name} invalid JSONL row")))?;
        let id = value
            .get(id_key)
            .or_else(|| value.get("_key"))
            .and_then(|key| key.as_i64())
            .filter(|id| *id > 0 || (*id == 0 && matches!(name, "types" | "groups" | "categories")))
            .ok_or_else(|| error(&format!("{name} invalid record key")))?;
        if value.get("_key").is_some_and(|v| v.as_i64() != Some(id)) {
            return Err(error("inconsistent record key"));
        }
        insert
            .execute(params![name, id, text])
            .map_err(|e| match e.sqlite_error_code() {
                Some(rusqlite::ErrorCode::ConstraintViolation) => {
                    error(&format!("{name} duplicate key"))
                }
                _ => e.into(),
            })?;
        rows += 1;
    }
    if rows == 0 {
        return Err(error(&format!("{name} empty table")));
    }
    *remaining -= bytes;
    tracing::debug!("[SDE] staged {name} rows={rows}");
    Ok(())
}

fn core_rows<T>(
    conn: &Connection,
    table: &str,
    parse: fn(&serde_json::Value) -> AppResult<T>,
) -> AppResult<Vec<T>> {
    let mut stmt = conn.prepare("SELECT data FROM sde_records WHERE table_name=?1")?;
    let mut rows = stmt.query([table])?;
    let mut data = vec![];
    while let Some(row) = rows.next()? {
        let value = serde_json::from_str(
            row.get_ref(0)?
                .as_str()
                .map_err(|_| error("invalid staged record"))?,
        )
        .map_err(|_| error("invalid staged record"))?;
        data.push(parse(&value)?);
    }
    if data.is_empty() {
        return Err(error(&format!("{table} missing from staged release")));
    }
    Ok(data)
}

fn validate_map(build: &FetchedBuild) -> AppResult<()> {
    if build.official.is_some()
        && build
            .solar_systems
            .iter()
            .any(|s| s.position.is_none() || s.region_id.is_none())
    {
        return Err(error("mapSolarSystems incomplete location data"));
    }
    let systems: HashSet<_> = build.solar_systems.iter().map(|s| s.system_id).collect();
    let gates: HashMap<_, _> = build
        .stargates
        .iter()
        .map(|g| (g.stargate_id, g.system_id))
        .collect();
    for gate in &build.stargates {
        let (Some(from), Some(to)) = (gate.system_id, gate.destination_system_id) else {
            return Err(error("mapStargates missing system reference"));
        };
        if from == to || !systems.contains(&from) || !systems.contains(&to) {
            return Err(error("mapStargates invalid solar system reference"));
        }
        // Historical mirrors may carry one edge per pair, without its reverse.
        if build.official.is_some()
            && gate
                .destination_stargate_id
                .and_then(|id| gates.get(&id).copied().flatten())
                != Some(to)
        {
            return Err(error("mapStargates invalid destination gate"));
        }
    }
    Ok(())
}

fn stage(
    conn: &mut Connection,
    build: &mut FetchedBuild,
    changed: &[&str],
) -> AppResult<ReferenceData> {
    let tx = conn.transaction()?;
    if let Some(release) = &mut build.official {
        tx.execute_batch(
            "CREATE TEMP TABLE pending_sde(
                table_name TEXT NOT NULL,
                record_id INTEGER NOT NULL,
                data TEXT NOT NULL,
                PRIMARY KEY(table_name,record_id)
            ) WITHOUT ROWID;
            CREATE TEMP TABLE changed_sde(name TEXT PRIMARY KEY);
            CREATE TEMP VIEW sde_records AS
                SELECT * FROM temp.pending_sde UNION ALL
                SELECT * FROM main.sde_records
                WHERE table_name NOT IN (SELECT name FROM temp.changed_sde);",
        )?;
        let mut remaining = RELEASE_LIMIT;
        for &(name, key) in TABLES {
            if let Some(file) = release.files.remove(name) {
                tx.execute("INSERT INTO changed_sde VALUES(?1)", [name])?;
                stage_file(&tx, name, key, file, &mut remaining)?;
            }
        }
        build.types = core_rows(&tx, "types", types_row)?;
        build.solar_systems = core_rows(&tx, "mapSolarSystems", solar_systems_row)?;
        build.stargates = core_rows(&tx, "mapStargates", stargates_row)?;
    }
    validate_map(build)?;
    let data = ReferenceData::prepare(
        &tx,
        build.official.is_some(),
        build
            .types
            .iter()
            .map(|r| (r.type_id, r.name.clone()))
            .collect(),
        build
            .solar_systems
            .iter()
            .map(|r| (r.system_id, r.name.clone()))
            .collect(),
    )?;
    tx.commit()?;
    tracing::debug!("[SDE] candidate validated tables={}", changed.len());
    Ok(data)
}

pub(crate) fn commit(
    conn: &mut Connection,
    snapshot: &LocalSdeSnapshot,
    mut build: FetchedBuild,
) -> AppResult<(SyncOutcome, Option<Box<ReferenceData>>)> {
    let changed: Vec<&str> = match &build.official {
        Some(r) => r.files.keys().copied().collect(),
        None => CORE.to_vec(),
    };
    let current = read_snapshot(conn)?;
    if !current.same_release(snapshot) {
        return Ok((
            SyncOutcome::NotModified {
                build_number: current.build_number,
            },
            None,
        ));
    }
    let data = stage(conn, &mut build, &changed)?;
    let result = publish(conn, snapshot, &build, &changed, data);
    // On a staging error the temporary objects roll back with their transaction.
    if build.official.is_some()
        && conn
            .execute_batch(
                "DROP VIEW temp.sde_records;
         DROP TABLE temp.pending_sde;
         DROP TABLE temp.changed_sde;",
            )
            .is_err()
    {
        tracing::warn!("[SDE] unable to discard temporary staging tables");
    }
    result
}

fn publish(
    conn: &mut Connection,
    snapshot: &LocalSdeSnapshot,
    build: &FetchedBuild,
    changed: &[&str],
    mut data: ReferenceData,
) -> AppResult<(SyncOutcome, Option<Box<ReferenceData>>)> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = read_snapshot(&tx)?;
    if !current.same_release(snapshot) {
        tracing::debug!("[SDE] dropped stale candidate");
        return Ok((
            SyncOutcome::NotModified {
                build_number: current.build_number,
            },
            None,
        ));
    }
    // Replay while the old and staged records are still available together.
    // The report and reference tables commit or roll back together.
    crate::sde::impact::publish(
        &tx,
        &current,
        &data,
        build.official.as_ref().map(|r| r.id.as_str()),
        build.build_number,
        &build.source,
        build
            .official
            .as_ref()
            .filter(|r| r.has_change_index)
            .map(|_| changed),
    )?;
    tx.execute("DELETE FROM sde_meta", [])?;
    if let Some(release) = &build.official {
        for name in changed {
            tx.execute("DELETE FROM main.sde_records WHERE table_name=?1", [name])?;
        }
        tx.execute(
            "INSERT INTO main.sde_records SELECT * FROM temp.pending_sde",
            [],
        )?;
        set(&tx, "release", &release.id)?;
        set(&tx, "versions", &serde_json::to_string(&release.versions)?)?;
    } else {
        tx.execute("DELETE FROM main.sde_records", [])?;
    }
    replace_core(
        &tx,
        &build.types,
        &build.solar_systems,
        &build.stargates,
        changed,
    )?;
    stamp(&tx, build.build_number, build.etag.as_deref())?;
    set(&tx, "source", &build.source)?;
    set(&tx, "updated", &serde_json::to_string(changed)?)?;
    checked(&tx)?;
    // Construct the graph from exactly the rows that are about to commit.
    // Invalid reciprocal links abort publication, retaining the previous graph.
    data.universe = crate::starmap::UniverseGraph::installed(&tx)?;
    tx.commit()?;
    tracing::info!("[SDE] published validated release tables={}", changed.len());
    Ok((
        SyncOutcome::Updated {
            build_number: build.build_number,
            types: build.types.len(),
            solar_systems: build.solar_systems.len(),
            stargates: build.stargates.len(),
        },
        Some(Box::new(data)),
    ))
}
