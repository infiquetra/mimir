//! Explicitly saved session goals. The caller serializes the goal and comparison
//! basis. Membership and claim ownership stay outside that opaque payload.

use std::collections::BTreeSet;

use rusqlite::{params, Connection, Transaction, TransactionBehavior};

use super::{coverage, repositories};
use crate::{
    error::{AppError, AppResult},
    names::NameResolver,
    pantry::{
        readiness::{Reservation, StationDraft},
        PantrySnapshot,
    },
};

#[derive(Clone, Debug)]
pub struct Saved {
    pub id: i64,
    pub owner: i64,
    pub pilots: BTreeSet<i64>,
    pub payload: String,
    pub claim: Option<(i64, i64)>,
}

pub struct Reserve<'a> {
    pub draft: &'a StationDraft,
    pub snapshot: &'a PantrySnapshot,
    pub expected: &'a [Reservation],
    pub names: &'a NameResolver,
}

fn unavailable() -> AppError {
    AppError::Message("Session unavailable. Check the selected pilots and permissions.".into())
}

pub(super) fn allowed(conn: &Connection, pilot: i64) -> AppResult<bool> {
    let Some(meta) = repositories::get_token_meta(conn, pilot)? else {
        return Ok(false);
    };
    let has = |scope: &str| meta.scopes.split_whitespace().any(|s| s == scope);
    if !has(coverage::QUEUE_SCOPE)
        || !coverage::Source::Skills.scope().is_some_and(has)
        || !coverage::Source::Assets.scope().is_some_and(has)
    {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT NOT EXISTS (SELECT 1 FROM decision_coverage WHERE character_id = ?1
         AND source IN ('skills','assets') AND status IN ('missing_scope','revoked'))",
        [pilot],
        |row| row.get(0),
    )?)
}

/// Insert only. Validate permissions and stock inside the same write transaction.
pub fn save(
    conn: &Connection,
    owner: i64,
    pilots: &BTreeSet<i64>,
    payload: &str,
    reserve: Option<Reserve<'_>>,
) -> AppResult<i64> {
    if owner <= 0 || pilots.is_empty() || payload.len() > 256 * 1024 || payload.trim().is_empty() {
        return Err(unavailable());
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for &pilot in pilots {
        if pilot <= 0 || !allowed(&tx, pilot)? {
            return Err(unavailable());
        }
    }
    let claim = if let Some(request) = reserve {
        let key = request.draft.plan.key();
        if !pilots.contains(&key.0)
            || request.draft.owners != BTreeSet::from([key.0])
            || request.expected.iter().any(|r| r.plan.key() == key)
        {
            return Err(unavailable());
        }
        repositories::reserve_station_plan_in(
            &tx,
            request.draft,
            request.snapshot,
            request.expected,
            request.names,
            false,
        )?;
        Some(key)
    } else {
        None
    };
    let (pilot, number) = claim.unzip();
    tx.execute(
        "INSERT INTO session_goals(owner_id,payload,claim_pilot,claim_number)
         VALUES (?1,?2,?3,?4)",
        params![owner, payload, pilot, number],
    )?;
    let id = tx.last_insert_rowid();
    for &pilot in pilots {
        tx.execute(
            "INSERT INTO session_pilots(goal_id,character_id) VALUES (?1,?2)",
            [id, pilot],
        )?;
    }
    tx.commit()?;
    tracing::debug!(reserved = claim.is_some(), "[DB] saved session goal");
    Ok(id)
}

/// Insert one goal with no station claim, inside the caller's write
/// transaction. The portable archive restore (#704) uses this so a restored
/// goal passes the same pilot checks as a saved one: stored permissions, and
/// `refused`, which answers whether the game refused a pilot's skill queue
/// during this run.
pub(super) fn insert_in(
    tx: &Transaction<'_>,
    owner: i64,
    pilots: &BTreeSet<i64>,
    payload: &str,
    refused: &dyn Fn(i64) -> bool,
) -> AppResult<i64> {
    if owner <= 0 || pilots.is_empty() || payload.len() > 256 * 1024 || payload.trim().is_empty() {
        return Err(unavailable());
    }
    for &pilot in pilots {
        if pilot <= 0 || !allowed(tx, pilot)? || refused(pilot) {
            return Err(unavailable());
        }
    }
    tx.execute(
        "INSERT INTO session_goals(owner_id,payload) VALUES (?1,?2)",
        params![owner, payload],
    )?;
    let id = tx.last_insert_rowid();
    for &pilot in pilots {
        tx.execute(
            "INSERT INTO session_pilots(goal_id,character_id) VALUES (?1,?2)",
            [id, pilot],
        )?;
    }
    tracing::debug!("[DB] restored session goal");
    Ok(id)
}

/// Keep the goal cursor open while checking its selected pilots so all reads
/// come from the same SQLite snapshot, including inside an enclosing transaction.
pub fn list(conn: &Connection, owner: i64) -> AppResult<Vec<Saved>> {
    let mut query = conn.prepare(
        "SELECT goal_id, payload, claim_pilot, claim_number FROM session_goals
         JOIN token_meta ON character_id = owner_id WHERE owner_id = ?1 ORDER BY goal_id DESC",
    )?;
    let mut members = conn.prepare("SELECT character_id FROM session_pilots WHERE goal_id = ?1")?;
    let mut rows = query.query([owner])?;
    let mut goals = Vec::new();
    'goal: while let Some(row) = rows.next()? {
        let id = row.get(0)?;
        let pilots = members
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<BTreeSet<i64>>>()?;
        for &pilot in &pilots {
            if !allowed(conn, pilot)? {
                continue 'goal;
            }
        }
        if !pilots.is_empty() {
            goals.push(Saved {
                id,
                owner,
                pilots,
                payload: row.get(1)?,
                claim: row.get::<_, Option<i64>>(2)?.zip(row.get(3)?),
            });
        }
    }
    tracing::debug!(count = goals.len(), "[DB] loaded session goals");
    Ok(goals)
}

pub fn delete(conn: &Connection, owner: i64, id: i64) -> AppResult<()> {
    if conn.execute(
        "DELETE FROM session_goals WHERE owner_id = ?1 AND goal_id = ?2",
        [owner, id],
    )? != 1
    {
        return Err(unavailable());
    }
    tracing::debug!("[DB] deleted session goal");
    Ok(())
}

/// Denied evidence only affects sessions that used the pilot as a candidate.
pub(super) fn forget_selected(conn: &Connection, pilot: i64) -> AppResult<()> {
    conn.execute(
        "DELETE FROM session_pilots WHERE character_id = ?1",
        [pilot],
    )?;
    Ok(())
}

/// Forget every goal involving this pilot, including those they merely own.
/// The single statement can participate in a caller's revocation transaction.
pub fn forget(conn: &Connection, pilot: i64) -> AppResult<()> {
    conn.execute(
        "DELETE FROM session_goals WHERE owner_id = ?1 OR goal_id IN
         (SELECT goal_id FROM session_pilots WHERE character_id = ?1)",
        [pilot],
    )?;
    tracing::debug!("[DB] cleared affected session goals");
    Ok(())
}

#[cfg(test)]
mod tests;
