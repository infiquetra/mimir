//! Decision coverage keeps a source's latest attempt and last complete observation.

use rusqlite::{params, Connection, OptionalExtension, Row, Transaction};
use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};
use crate::esi::models::{AssetItem, CharacterSkills};
use crate::pantry::indexer::PantryItem;

use super::repositories::{self, CharacterSkillRow};

pub const QUEUE_SCOPE: &str = "esi-skills.read_skillqueue.v1";

#[derive(Clone, Copy, Eq, PartialEq, Debug, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub enum Source {
    Skills,
    Assets,
    Jobs,
    Market { region: i64, type_id: i64 },
}

impl Source {
    pub fn scope(self) -> Option<&'static str> {
        match self {
            Self::Skills => Some("esi-skills.read_skills.v1"),
            Self::Assets => Some("esi-assets.read_assets.v1"),
            Self::Jobs => Some("esi-industry.read_character_jobs.v1"),
            Self::Market { .. } => None,
        }
    }

    fn key(self) -> (&'static str, i64, i64) {
        match self {
            Self::Skills => ("skills", 0, 0),
            Self::Assets => ("assets", 0, 0),
            Self::Jobs => ("jobs", 0, 0),
            Self::Market { region, type_id } => ("market", region, type_id),
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Debug, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub enum Status {
    Complete,
    GenuineEmpty,
    MissingScope,
    Revoked,
    Stale,
    Partial,
    Offline,
    WaitingToRetry,
    Failed,
}

impl Status {
    const ALL: [Self; 9] = [
        Self::Complete,
        Self::GenuineEmpty,
        Self::MissingScope,
        Self::Revoked,
        Self::Stale,
        Self::Partial,
        Self::Offline,
        Self::WaitingToRetry,
        Self::Failed,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::GenuineEmpty => "genuine_empty",
            Self::MissingScope => "missing_scope",
            Self::Revoked => "revoked",
            Self::Stale => "stale",
            Self::Partial => "partial",
            Self::Offline => "offline",
            Self::WaitingToRetry => "waiting_to_retry",
            Self::Failed => "failed",
        }
    }
}

/// Latest attempt metadata plus the last complete observation, if still authorized.
/// All times are Unix seconds. The count describes the last complete payload.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
pub struct Record {
    pub owner: i64,
    pub source: Source,
    pub status: Status,
    pub requested_at: i64,
    pub completed_at: i64,
    pub observed_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub retry_at: Option<i64>,
    pub etag: Option<String>,
    pub pages: u32,
    pub expected: Option<u32>,
    pub count: usize,
}

/// Save an attempt and replace the authorized observation on a complete response.
/// Callers fence owner and grant changes before saving a finished request.
pub fn save(db: &Connection, record: &Record, payload: Option<&str>) -> AppResult<()> {
    let (kind, region, type_id) = record.source.key();
    let owner = record.owner;
    let status = record.status.key();
    let tx = db.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO decision_coverage (
            character_id, source, region, type_id, status, requested_at, completed_at,
            retry_at, pages, expected
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (character_id, source, region, type_id) DO UPDATE SET
            status = excluded.status, requested_at = excluded.requested_at,
            completed_at = excluded.completed_at, retry_at = excluded.retry_at,
            pages = excluded.pages, expected = excluded.expected",
        params![
            owner,
            kind,
            region,
            type_id,
            status,
            record.requested_at,
            record.completed_at,
            record.retry_at,
            record.pages,
            record.expected,
        ],
    )?;
    match record.status {
        Status::Complete | Status::GenuineEmpty => {
            let (Some(body), Some(observed_at)) = (payload, record.observed_at) else {
                return Err(AppError::Message(
                    "[DB] complete coverage requires a dated payload".to_owned(),
                ));
            };
            replace_legacy_snapshot(&tx, owner, record.source, body)?;
            if record.source == Source::Assets {
                tx.execute(
                    "UPDATE pantry_observations SET observed_at=?2 WHERE character_id=?1",
                    params![owner, observed_at],
                )?;
            }
            tx.execute(
                "UPDATE decision_coverage SET payload_json = ?5, observed_at = ?6,
                    expires_at = ?7, etag = ?8, item_count = ?9
                 WHERE character_id = ?1 AND source = ?2 AND region = ?3 AND type_id = ?4",
                params![
                    owner,
                    kind,
                    region,
                    type_id,
                    body,
                    observed_at,
                    record.expires_at,
                    record.etag,
                    record.count,
                ],
            )?;
        }
        Status::MissingScope | Status::Revoked => {
            tx.execute(
                "UPDATE decision_coverage SET payload_json = NULL, observed_at = NULL,
                    expires_at = NULL, etag = NULL, item_count = 0
                 WHERE character_id = ?1 AND source = ?2 AND region = ?3 AND type_id = ?4",
                params![owner, kind, region, type_id],
            )?;
            clear_legacy_snapshot(&tx, owner, record.source)?;
        }
        Status::Stale
        | Status::Partial
        | Status::Offline
        | Status::WaitingToRetry
        | Status::Failed => {
            if record.source == Source::Assets {
                repositories::invalidate_observation(&tx, owner)?;
            }
        }
    }
    tx.commit()?;
    tracing::debug!(source = kind, status, "[ESI] saved decision coverage");
    Ok(())
}

/// List evidence metadata for a linked character.
pub fn list(db: &Connection, owner: i64) -> AppResult<Vec<Record>> {
    let mut stmt = db.prepare(
        "SELECT source, region, type_id, status, requested_at, completed_at,
                observed_at, expires_at, retry_at, etag, pages, expected, item_count
         FROM decision_coverage WHERE character_id = ?1 ORDER BY source, region, type_id",
    )?;
    let records = stmt
        .query_map([owner], |row| read_record(row, owner))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    tracing::debug!(count = records.len(), "[ESI] loaded decision coverage");
    Ok(records)
}

fn read_record(row: &Row<'_>, owner: i64) -> rusqlite::Result<Record> {
    let source = match row.get_ref(0)?.as_str()? {
        "skills" => Source::Skills,
        "assets" => Source::Assets,
        "jobs" => Source::Jobs,
        "market" => Source::Market {
            region: row.get(1)?,
            type_id: row.get(2)?,
        },
        _ => return Err(invalid_key(0)),
    };
    let key = row.get_ref(3)?.as_str()?;
    let status = Status::ALL
        .into_iter()
        .find(|status| status.key() == key)
        .ok_or_else(|| invalid_key(3))?;
    Ok(Record {
        owner,
        source,
        status,
        requested_at: row.get(4)?,
        completed_at: row.get(5)?,
        observed_at: row.get(6)?,
        expires_at: row.get(7)?,
        retry_at: row.get(8)?,
        etag: row.get(9)?,
        pages: row.get(10)?,
        expected: row.get(11)?,
        count: row.get(12)?,
    })
}

fn invalid_key(column: usize) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        rusqlite::types::Type::Text,
        "unrecognized decision coverage value".into(),
    )
}

/// Read the last complete authorized payload, even when a later attempt failed.
pub fn payload(db: &Connection, owner: i64, source: Source) -> AppResult<Option<String>> {
    let (kind, region, type_id) = source.key();
    let body = db
        .query_row(
            "SELECT payload_json FROM decision_coverage
             WHERE character_id = ?1 AND source = ?2 AND region = ?3 AND type_id = ?4",
            params![owner, kind, region, type_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    tracing::debug!(
        source = kind,
        found = body.is_some(),
        "[ESI] loaded decision coverage payload"
    );
    Ok(body)
}

/// Purge an owner's decision coverage and the related legacy cache rows.
pub fn clear(db: &Connection, owner: i64) -> AppResult<()> {
    let tx = db.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM decision_coverage WHERE character_id = ?1",
        [owner],
    )?;
    clear_legacy_snapshot(&tx, owner, Source::Assets)?;
    clear_legacy_snapshot(&tx, owner, Source::Skills)?;
    tx.commit()?;
    tracing::debug!("[ESI] cleared decision coverage");
    Ok(())
}

/// A removed grant invalidates its evidence even if the user re-grants it
/// before the next screen is painted. Share the token metadata transaction.
pub(super) fn purge_lost_scopes(
    tx: &Transaction<'_>,
    owner: i64,
    previous: &str,
    current: &str,
) -> AppResult<()> {
    if previous.split_whitespace().any(|s| s == QUEUE_SCOPE)
        && !current.split_whitespace().any(|s| s == QUEUE_SCOPE)
    {
        super::session::forget_selected(tx, owner)?;
        tx.execute("DELETE FROM skill_queue WHERE character_id=?1", [owner])?;
    }
    for source in [Source::Skills, Source::Assets, Source::Jobs] {
        let Some(scope) = source.scope() else {
            continue;
        };
        if previous.split_whitespace().any(|s| s == scope)
            && !current.split_whitespace().any(|s| s == scope)
        {
            tx.execute(
                "DELETE FROM decision_coverage WHERE character_id=?1 AND source=?2",
                params![owner, source.key().0],
            )?;
            clear_legacy_snapshot(tx, owner, source)?;
        }
    }
    Ok(())
}

fn clear_legacy_snapshot(tx: &Transaction<'_>, owner: i64, source: Source) -> AppResult<()> {
    if matches!(source, Source::Assets | Source::Skills) {
        super::session::forget_selected(tx, owner)?;
    }
    let tables: &[&str] = match source {
        Source::Assets => &["character_assets", "pantry_observations"],
        Source::Skills => &["character_skills", "skill_queue"],
        Source::Jobs | Source::Market { .. } => &[],
    };
    for table in tables {
        tx.execute(
            &format!("DELETE FROM {table} WHERE character_id = ?1"),
            [owner],
        )?;
    }
    Ok(())
}

fn replace_legacy_snapshot(
    tx: &Transaction<'_>,
    owner: i64,
    source: Source,
    body: &str,
) -> AppResult<()> {
    match source {
        Source::Assets => {
            let assets: Vec<AssetItem> = serde_json::from_str(body).map_err(|_| {
                AppError::Message("[DB] invalid complete asset coverage payload".to_owned())
            })?;
            let rows: Vec<_> = assets
                .iter()
                .map(|asset| PantryItem::from_asset(owner, asset).to_row())
                .collect();
            repositories::replace_character_assets_in(tx, owner, &rows)?;
        }
        Source::Skills => {
            let skills: CharacterSkills = serde_json::from_str(body).map_err(|_| {
                AppError::Message("[DB] invalid complete skill coverage payload".to_owned())
            })?;
            let rows: Vec<_> = skills
                .skills
                .into_iter()
                .map(|skill| CharacterSkillRow {
                    character_id: owner,
                    skill_id: skill.skill_id,
                    active_skill_level: skill.active_skill_level,
                    trained_skill_level: skill.trained_skill_level,
                    skillpoints_in_skill: skill.skillpoints_in_skill,
                })
                .collect();
            repositories::replace_character_skills_in(tx, owner, &rows)?;
        }
        Source::Jobs | Source::Market { .. } => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests;
