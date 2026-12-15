//! Typed CRUD per table plus the wallet aggregates the dashboard needs.
//!
//! Every function takes `&rusqlite::Connection`; multi-row writes open an
//! `unchecked_transaction` so a failed refresh never leaves a half-written
//! queue or wallet behind. No token values are ever stored here —
//! `token_meta` holds scopes and expiry only. Dates are stored as the
//! ISO-8601 text ESI returns (`2026-11-15T00:00:00Z`), so lexicographic
//! ordering is chronological ordering.

use rusqlite::{params, OptionalExtension};
pub mod variants;

use crate::error::{AppError, AppResult};
use crate::esi::models::DynamicItem;
use crate::pantry::{
    indexer::{StockKey, ASSETS_SCOPE},
    readiness::{Reservation, StationDraft, StationPlan},
    PantrySnapshot,
};
use crate::skills::plans::{normalize_plan_text, validate_plan, SkillPlan, SkillPlanEntry};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CharacterRow {
    pub character_id: i64,
    pub name: String,
    pub corporation_id: i64,
    pub alliance_id: Option<i64>,
    pub is_active: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SkillQueueRow {
    pub character_id: i64,
    pub queue_position: i32,
    pub skill_id: i64,
    pub finished_level: i32,
    pub start_date: Option<String>,
    pub finish_date: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CharacterSkillRow {
    pub character_id: i64,
    pub skill_id: i64,
    pub active_skill_level: i32,
    pub trained_skill_level: i32,
    pub skillpoints_in_skill: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WalletBalanceRow {
    pub character_id: i64,
    pub balance: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WalletJournalRow {
    pub id: i64,
    pub character_id: i64,
    pub amount: f64,
    pub balance: f64,
    pub date: String,
    pub description: String,
    pub ref_type: String,
    pub first_party_id: Option<i64>,
    pub second_party_id: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WalletTransactionRow {
    pub transaction_id: i64,
    pub character_id: i64,
    pub journal_ref_id: i64,
    pub date: String,
    pub type_id: i64,
    pub quantity: i64,
    pub unit_price: f64,
    pub is_buy: bool,
    pub is_personal: bool,
    pub client_id: i64,
    pub location_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoyaltyRow {
    pub character_id: i64,
    pub corporation_id: i64,
    pub loyalty_points: i64,
}

/// One persisted `universe_names` row (the F2 mirror of F1's
/// `esi::models::UniverseName`, so storage callers need no ESI types).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UniverseNameRow {
    pub id: i64,
    pub name: String,
    pub category: String,
}

/// Non-secret token metadata. There is no field for a token value by
/// design; tokens live in the F1 keyring / 0600-file store.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TokenMetaRow {
    pub character_id: i64,
    /// Space-separated granted scopes, as returned by EVE SSO.
    pub scopes: String,
    /// Access-token expiry as unix seconds (0 when unknown).
    pub expires_at: i64,
}

/// One day of wallet movement for the dashboard trend card.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WalletDayRow {
    /// `YYYY-MM-DD` (first ten characters of the stored ESI date).
    pub day: String,
    pub income: f64,
    pub expense: f64,
    pub net: f64,
}

/// Journal totals grouped by ESI `ref_type` for wallet analytics.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RefTypeTotalRow {
    pub ref_type: String,
    pub total: f64,
    pub entries: i64,
}

fn now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

/// `YYYY-MM-DD` cutoff `days` before today (UTC), for range aggregates.
fn cutoff_day(days: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::days(days))
        .format("%Y-%m-%d")
        .to_string()
}

// ---------------------------------------------------------------------------
// Characters
// ---------------------------------------------------------------------------

fn character_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CharacterRow> {
    let is_active: i64 = row.get(4)?;
    Ok(CharacterRow {
        character_id: row.get(0)?,
        name: row.get(1)?,
        corporation_id: row.get(2)?,
        alliance_id: row.get(3)?,
        is_active: is_active != 0,
    })
}

const CHARACTER_COLS: &str = "character_id, name, corporation_id, alliance_id, is_active";

pub fn upsert_character(conn: &rusqlite::Connection, row: &CharacterRow) -> AppResult<()> {
    tracing::debug!("[CHAR] saving pilot");
    conn.execute(
        "INSERT INTO characters \
         (character_id, name, corporation_id, alliance_id, is_active, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT(character_id) DO UPDATE SET \
           name=excluded.name, corporation_id=excluded.corporation_id, \
           alliance_id=excluded.alliance_id, is_active=excluded.is_active, \
           updated_at=excluded.updated_at",
        params![
            row.character_id,
            row.name,
            row.corporation_id,
            row.alliance_id,
            row.is_active as i64,
            now_iso()
        ],
    )?;
    Ok(())
}

pub fn list_characters(conn: &rusqlite::Connection) -> AppResult<Vec<CharacterRow>> {
    tracing::debug!("[DB] list_characters entry");
    let mut stmt = conn.prepare(&format!(
        "SELECT {CHARACTER_COLS} FROM characters ORDER BY name COLLATE NOCASE"
    ))?;
    let rows = stmt.query_map([], character_from_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    tracing::debug!("[DB] list_characters exit count={}", out.len());
    Ok(out)
}

pub fn get_character(
    conn: &rusqlite::Connection,
    character_id: i64,
) -> AppResult<Option<CharacterRow>> {
    tracing::debug!("[DB] checking linked pilot");
    let row = conn
        .query_row(
            &format!("SELECT {CHARACTER_COLS} FROM characters WHERE character_id = ?1"),
            params![character_id],
            character_from_row,
        )
        .optional()?;
    Ok(row)
}

pub fn active_character(conn: &rusqlite::Connection) -> AppResult<Option<CharacterRow>> {
    tracing::debug!("[DB] active_character entry");
    let row = conn
        .query_row(
            &format!(
                "SELECT {CHARACTER_COLS} FROM characters WHERE is_active != 0 \
                 ORDER BY character_id LIMIT 1"
            ),
            [],
            character_from_row,
        )
        .optional()?;
    Ok(row)
}

/// Make exactly one character active (the character-rail switch).
pub fn set_active_character(conn: &rusqlite::Connection, character_id: i64) -> AppResult<()> {
    tracing::info!("[CHAR] updating pilot selection");
    let tx = conn.unchecked_transaction()?;
    tx.execute("UPDATE characters SET is_active = 0", [])?;
    let changed = tx.execute(
        "UPDATE characters SET is_active = 1 WHERE character_id = ?1",
        params![character_id],
    )?;
    tx.commit()?;
    if changed == 0 {
        tracing::warn!("[CHAR] selection matched no pilot");
    }
    Ok(())
}

pub(crate) fn deadline_ledger(
    conn: &rusqlite::Connection,
    owner: i64,
) -> AppResult<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT ledger FROM deadline_digest WHERE character_id=?1",
            [owner],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn save_deadline_ledger(
    conn: &rusqlite::Connection,
    owner: i64,
    ledger: &str,
) -> AppResult<()> {
    conn.execute(
        "INSERT INTO deadline_digest(character_id,ledger) VALUES (?1,?2)
         ON CONFLICT(character_id) DO UPDATE SET ledger=excluded.ledger",
        params![owner, ledger],
    )?;
    Ok(())
}

/// Delete a character and every cached row that belongs to it, including
/// its token metadata. Returns false when the character did not exist.
pub fn delete_character(conn: &rusqlite::Connection, character_id: i64) -> AppResult<bool> {
    tracing::info!("[CHAR] deleting character and cached data");
    let tx = conn.unchecked_transaction()?;
    for table in [
        "wealth_lines",
        "wealth_owners",
        "character_assets",
        "decision_coverage",
        "skill_plan_entries",
        "saved_plan_impact",
        "skill_plans",
        "skill_queue",
        "character_skills",
        "wallet_balances",
        "wallet_journal",
        "wallet_transactions",
        "loyalty_points",
        "corp_cache",
        "corp_revocations",
        "corp_grant_generations",
        "token_meta",
        "exploration_signatures",
        "exploration_connections",
    ] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE character_id = ?1"),
            params![character_id],
        )?;
    }
    let changed = tx.execute(
        "DELETE FROM characters WHERE character_id = ?1",
        params![character_id],
    )?;
    tx.commit()?;
    Ok(changed > 0)
}

pub fn character_count(conn: &rusqlite::Connection) -> AppResult<i64> {
    tracing::debug!("[DB] character_count entry");
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM characters", [], |r| r.get(0))?;
    Ok(count)
}

// ---------------------------------------------------------------------------
// Character assets (Pantry index, card #642)
// ---------------------------------------------------------------------------

/// One persisted Pantry row: a single owned item instance.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CharacterAssetRow {
    pub character_id: i64,
    pub item_id: i64,
    pub type_id: i64,
    pub location_id: i64,
    pub location_flag: String,
    pub location_type: String,
    pub quantity: i64,
    pub is_singleton: bool,
    pub is_blueprint_copy: bool,
    /// ESI carried `is_blueprint_copy` at all (`Some`): this row
    /// is a blueprint (copy or original). Persisted separately
    /// because `is_blueprint_copy == false` alone cannot tell
    /// an original apart from a non-blueprint after reload.
    pub is_blueprint: bool,
}

/// Replace one character's Pantry rows atomically: a failed refresh
/// never leaves a half-written asset list behind.
pub fn replace_character_assets(
    conn: &rusqlite::Connection,
    character_id: i64,
    rows: &[CharacterAssetRow],
) -> AppResult<()> {
    let tx = conn.unchecked_transaction()?;
    replace_character_assets_in(&tx, character_id, rows)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn replace_character_assets_in(
    tx: &rusqlite::Transaction<'_>,
    character_id: i64,
    rows: &[CharacterAssetRow],
) -> AppResult<()> {
    tracing::debug!("[PANTRY] replacing cached assets count={}", rows.len());
    if rows.iter().any(|row| row.character_id != character_id) {
        return Err(AppError::Message(
            "Asset ownership could not be verified.".into(),
        ));
    }
    tx.execute(
        "DELETE FROM character_assets WHERE character_id = ?1",
        params![character_id],
    )?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO character_assets \
             (character_id, item_id, type_id, location_id, location_flag, location_type, quantity, is_singleton, is_blueprint_copy, is_blueprint) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        for row in rows {
            stmt.execute(params![
                character_id,
                row.item_id,
                row.type_id,
                row.location_id,
                row.location_flag,
                row.location_type,
                row.quantity,
                row.is_singleton as i64,
                row.is_blueprint_copy as i64,
                row.is_blueprint as i64
            ])?;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO pantry_observations(character_id, observed_at) VALUES (?1, ?2)",
        params![character_id, chrono::Utc::now().timestamp()],
    )?;
    Ok(())
}

pub fn asset_observation(conn: &rusqlite::Connection, owner: i64) -> AppResult<Option<(i64, i64)>> {
    Ok(conn
        .query_row(
            "SELECT revision, observed_at FROM pantry_observations WHERE character_id=?1",
            [owner],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

pub fn invalidate_observation(conn: &rusqlite::Connection, owner: i64) -> AppResult<()> {
    conn.execute(
        "DELETE FROM pantry_observations WHERE character_id=?1",
        [owner],
    )?;
    Ok(())
}

fn station_changed() -> AppError {
    AppError::Message("Stock or reservations changed. Review the plan again.".into())
}

pub fn station_reservations(conn: &rusqlite::Connection) -> AppResult<Vec<Reservation>> {
    let mut stmt = conn.prepare(
        "SELECT p.character_id, p.plan_number, p.recipe,
        c.owner_id, c.station_id, c.type_id, c.quantity
        FROM station_plans p LEFT JOIN station_claims c USING(character_id, plan_number)
        ORDER BY p.character_id, p.plan_number",
    )?;
    let mut rows = stmt.query([])?;
    let mut ledger: Vec<Reservation> = Vec::new();
    while let Some(row) = rows.next()? {
        let key = (row.get(0)?, row.get(1)?);
        if ledger.last().is_none_or(|entry| entry.plan.key() != key) {
            let plan: StationPlan =
                serde_json::from_str(row.get_ref(2)?.as_str().map_err(|_| station_changed())?)?;
            if !plan.valid() || plan.key() != key {
                return Err(station_changed());
            }
            ledger.push(Reservation {
                plan,
                ..Default::default()
            });
        }
        if let Some(owner) = row.get(3)? {
            let pool = StockKey {
                owner,
                station: row.get(4)?,
                kind: row.get(5)?,
            };
            let entry = ledger.last_mut().ok_or_else(station_changed)?;
            entry.claims.insert(pool, row.get(6)?);
        }
    }
    Ok(ledger)
}

/// Check both the ledger and every approved owner's exact asset revision
/// inside the write transaction. An old preview cannot spend refreshed units.
pub fn reserve_station_plan(
    conn: &rusqlite::Connection,
    draft: &StationDraft,
    snapshot: &PantrySnapshot,
    expected: &[Reservation],
    names: &crate::names::NameResolver,
    reconcile: bool,
) -> AppResult<Vec<Reservation>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    reserve_station_plan_in(&tx, draft, snapshot, expected, names, reconcile)?;
    let ledger = station_reservations(&tx)?;
    tx.commit()?;
    tracing::debug!("[PANTRY] committed station plan reconcile={}", reconcile);
    Ok(ledger)
}

/// A session goal and its station reservation share one immediate transaction.
pub(super) fn reserve_station_plan_in(
    tx: &rusqlite::Transaction<'_>,
    draft: &StationDraft,
    snapshot: &PantrySnapshot,
    expected: &[Reservation],
    names: &crate::names::NameResolver,
    reconcile: bool,
) -> AppResult<()> {
    if station_reservations(tx)? != expected {
        return Err(station_changed());
    }
    for &owner in &draft.owners {
        let granted = get_token_meta(tx, owner)?
            .is_some_and(|meta| meta.scopes.split_whitespace().any(|s| s == ASSETS_SCOPE));
        let (revision, stamp) = asset_observation(tx, owner)?.ok_or_else(station_changed)?;
        if !granted
            || snapshot.revisions.get(&owner) != Some(&revision)
            || snapshot.observed.get(&owner) != Some(&stamp)
        {
            return Err(station_changed());
        }
    }
    let report = draft
        .evaluate(snapshot, expected, names, chrono::Utc::now().timestamp())
        .filter(|report| report.reservable(reconcile))
        .ok_or_else(station_changed)?;
    let plan = &draft.plan;
    let (pilot, number) = plan.key();
    tx.execute(
        "DELETE FROM station_plans WHERE character_id=?1 AND plan_number=?2",
        params![pilot, number],
    )?;
    tx.execute(
        "INSERT INTO station_plans(character_id, plan_number, recipe) VALUES (?1, ?2, ?3)",
        params![pilot, number, serde_json::to_string(plan)?],
    )?;
    {
        let mut stmt = tx.prepare("INSERT INTO station_claims(character_id, plan_number, owner_id, station_id, type_id, quantity)
                                   VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?;
        for (pool, count) in report.reservation.claims {
            stmt.execute(params![
                pilot,
                number,
                pool.owner,
                pool.station,
                pool.kind,
                count
            ])?;
        }
    }
    Ok(())
}

pub fn release_station_plan(
    conn: &rusqlite::Connection,
    pilot: i64,
    number: i64,
    expected: &[Reservation],
) -> AppResult<Vec<Reservation>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    if station_reservations(&tx)? != expected
        || tx.execute(
            "DELETE FROM station_plans WHERE character_id=?1 AND plan_number=?2",
            params![pilot, number],
        )? != 1
    {
        return Err(station_changed());
    }
    let ledger = station_reservations(&tx)?;
    tx.commit()?;
    tracing::debug!("[PANTRY] released local station plan");
    Ok(ledger)
}

fn query_character_assets(
    conn: &rusqlite::Connection,
    sql: &str,
    character_id: Option<i64>,
) -> AppResult<Vec<CharacterAssetRow>> {
    let mut stmt = conn.prepare(sql)?;
    let map_row = |row: &rusqlite::Row<'_>| {
        Ok(CharacterAssetRow {
            character_id: row.get(0)?,
            item_id: row.get(1)?,
            type_id: row.get(2)?,
            location_id: row.get(3)?,
            location_flag: row.get(4)?,
            location_type: row.get(5)?,
            quantity: row.get(6)?,
            is_singleton: row.get::<_, i64>(7)? != 0,
            is_blueprint_copy: row.get::<_, i64>(8)? != 0,
            is_blueprint: row.get::<_, i64>(9)? != 0,
        })
    };
    let rows = match character_id {
        Some(id) => stmt.query_map(params![id], map_row)?,
        None => stmt.query_map([], map_row)?,
    };
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn list_character_assets(
    conn: &rusqlite::Connection,
    character_id: i64,
) -> AppResult<Vec<CharacterAssetRow>> {
    tracing::debug!("[PANTRY] listing character assets");
    query_character_assets(
        conn,
        "SELECT character_id, item_id, type_id, location_id, location_flag, location_type, quantity, is_singleton, is_blueprint_copy, is_blueprint \
         FROM character_assets WHERE character_id = ?1 ORDER BY item_id",
        Some(character_id),
    )
}

pub fn list_all_character_assets(conn: &rusqlite::Connection) -> AppResult<Vec<CharacterAssetRow>> {
    tracing::debug!("[PANTRY] list_all_character_assets entry");
    query_character_assets(
        conn,
        "SELECT character_id, item_id, type_id, location_id, location_flag, location_type, quantity, is_singleton, is_blueprint_copy, is_blueprint \
         FROM character_assets ORDER BY character_id, item_id",
        None,
    )
}

// ---------------------------------------------------------------------------
// Skills
// ---------------------------------------------------------------------------

pub fn replace_skill_queue(
    conn: &rusqlite::Connection,
    character_id: i64,
    rows: &[SkillQueueRow],
) -> AppResult<()> {
    tracing::debug!(
        "[SKILLS] replace_skill_queue character_id={} count={}",
        character_id,
        rows.len()
    );
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM skill_queue WHERE character_id = ?1",
        params![character_id],
    )?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO skill_queue \
             (character_id, queue_position, skill_id, finished_level, start_date, finish_date) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for row in rows {
            stmt.execute(params![
                character_id,
                row.queue_position,
                row.skill_id,
                row.finished_level,
                row.start_date,
                row.finish_date
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn list_skill_queue(
    conn: &rusqlite::Connection,
    character_id: i64,
) -> AppResult<Vec<SkillQueueRow>> {
    tracing::debug!("[SKILLS] reading pilot queue");
    let mut stmt = conn.prepare(
        "SELECT character_id, queue_position, skill_id, finished_level, start_date, finish_date \
         FROM skill_queue WHERE character_id = ?1 ORDER BY queue_position",
    )?;
    let rows = stmt.query_map(params![character_id], |row| {
        Ok(SkillQueueRow {
            character_id: row.get(0)?,
            queue_position: row.get(1)?,
            skill_id: row.get(2)?,
            finished_level: row.get(3)?,
            start_date: row.get(4)?,
            finish_date: row.get(5)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn replace_character_skills(
    conn: &rusqlite::Connection,
    character_id: i64,
    rows: &[CharacterSkillRow],
) -> AppResult<()> {
    let tx = conn.unchecked_transaction()?;
    replace_character_skills_in(&tx, character_id, rows)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn replace_character_skills_in(
    tx: &rusqlite::Transaction<'_>,
    character_id: i64,
    rows: &[CharacterSkillRow],
) -> AppResult<()> {
    tracing::debug!("[SKILLS] replacing cached skills count={}", rows.len());
    tx.execute(
        "DELETE FROM character_skills WHERE character_id = ?1",
        params![character_id],
    )?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO character_skills \
             (character_id, skill_id, active_skill_level, trained_skill_level, \
              skillpoints_in_skill) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for row in rows {
            stmt.execute(params![
                character_id,
                row.skill_id,
                row.active_skill_level,
                row.trained_skill_level,
                row.skillpoints_in_skill
            ])?;
        }
    }
    Ok(())
}

pub fn list_character_skills(
    conn: &rusqlite::Connection,
    character_id: i64,
) -> AppResult<Vec<CharacterSkillRow>> {
    tracing::debug!(
        "[SKILLS] list_character_skills character_id={}",
        character_id
    );
    let mut stmt = conn.prepare(
        "SELECT character_id, skill_id, active_skill_level, trained_skill_level, \
         skillpoints_in_skill FROM character_skills WHERE character_id = ?1 \
         ORDER BY skill_id",
    )?;
    let rows = stmt.query_map(params![character_id], |row| {
        Ok(CharacterSkillRow {
            character_id: row.get(0)?,
            skill_id: row.get(1)?,
            active_skill_level: row.get(2)?,
            trained_skill_level: row.get(3)?,
            skillpoints_in_skill: row.get(4)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Total trained SP for a character (sum over the cached skill rows).
pub fn total_skillpoints(conn: &rusqlite::Connection, character_id: i64) -> AppResult<i64> {
    tracing::debug!("[SKILLS] total_skillpoints character_id={}", character_id);
    let total: i64 = conn.query_row(
        "SELECT COALESCE(SUM(skillpoints_in_skill), 0) FROM character_skills \
         WHERE character_id = ?1",
        params![character_id],
        |r| r.get(0),
    )?;
    Ok(total)
}

// ---------------------------------------------------------------------------
// Skill plans (user-authored; design section 5)
// ---------------------------------------------------------------------------
//
// Deviation from the file's *Row habit, recorded in the design: every
// existing *Row mirrors an ESI wire shape into storage; plans have no
// wire shape, so a parallel SkillPlanRow would be a field-for-field
// copy with conversion boilerplate at every call site and no second
// representation to justify it. Functions take the section 4 model
// types directly. Timestamps are caller-supplied RFC 3339 text (`now`)
// so repository tests are deterministic; lexicographic ordering of
// this text shape is chronological (the module rule). No function
// reads the clock, the SDE, or AppState.

/// Create one plan with `created_at = updated_at = now`; returns the
/// storage-assigned `plan_id`. Validates text first; an invalid name
/// is an `Err`, never a stored empty name.
pub fn create_skill_plan(
    conn: &rusqlite::Connection,
    character_id: i64,
    name: &str,
    description: &str,
    now: &str,
) -> AppResult<i64> {
    tracing::debug!("[PLANS] creating local skill plan");
    let (name, description) =
        normalize_plan_text(name, description).map_err(|msg| AppError::Message(msg.to_string()))?;
    conn.execute(
        "INSERT INTO skill_plans (character_id, name, description, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![character_id, name, description, now, now],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Save a complete local plan for the chosen linked pilot. Repeating an
/// identical save returns the existing plan without changing its timestamp.
pub fn save_fit_plan(
    conn: &rusqlite::Connection,
    character_id: i64,
    name: &str,
    entries: &[SkillPlanEntry],
    now: &str,
) -> AppResult<i64> {
    let tx = conn.unchecked_transaction()?;
    let plan = SkillPlan {
        character_id,
        name: name.to_owned(),
        entries: entries.to_vec(),
        ..Default::default()
    };
    validate_plan(&plan).map_err(|err| AppError::Message(err.to_string()))?;
    if entries.is_empty()
        || !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM characters WHERE character_id=?1)",
            [character_id],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Err(AppError::Message(
            "No linked pilot or remaining training".into(),
        ));
    }
    if let Some(existing) = list_skill_plans(&tx, character_id)?
        .into_iter()
        .find(|p| p.entries == entries)
    {
        return Ok(existing.plan_id);
    }
    let id = create_skill_plan(&tx, character_id, name, "", now)?;
    insert_plan_entries(&tx, character_id, id, entries)?;
    tx.commit()?;
    tracing::debug!("[SKILLS] saved local fit plan entries={}", entries.len());
    Ok(id)
}

/// Insert one complete plan inside the caller's write transaction. The
/// portable archive restore (#704) uses this so a restored plan passes the
/// same validation as an edited one and lands with its entries or not at all.
pub(super) fn insert_skill_plan_in(
    tx: &rusqlite::Transaction<'_>,
    character_id: i64,
    name: &str,
    description: &str,
    entries: &[SkillPlanEntry],
    now: &str,
) -> AppResult<i64> {
    let plan = SkillPlan {
        character_id,
        name: name.to_owned(),
        description: description.to_owned(),
        entries: entries.to_vec(),
        ..Default::default()
    };
    validate_plan(&plan).map_err(|err| AppError::Message(err.to_string()))?;
    let id = create_skill_plan(tx, character_id, name, description, now)?;
    insert_plan_entries(tx, character_id, id, entries)?;
    tracing::debug!(
        "[PLANS] restored local skill plan entries={}",
        entries.len()
    );
    Ok(id)
}

/// Rename one plan, stamping `updated_at`. Both keys must match
/// (rank 4: a plan id alone never authorizes a cross-character write).
/// Returns `false` when no row matched.
pub fn update_skill_plan_text(
    conn: &rusqlite::Connection,
    character_id: i64,
    plan_id: i64,
    name: &str,
    description: &str,
    now: &str,
) -> AppResult<bool> {
    tracing::debug!(
        "[PLANS] update_skill_plan_text character_id={} plan_id={}",
        character_id,
        plan_id
    );
    let (name, description) =
        normalize_plan_text(name, description).map_err(|msg| AppError::Message(msg.to_string()))?;
    let changed = conn.execute(
        "UPDATE skill_plans SET name = ?3, description = ?4, updated_at = ?5 \
         WHERE character_id = ?1 AND plan_id = ?2",
        params![character_id, plan_id, name, description, now],
    )?;
    Ok(changed > 0)
}

/// Replace a plan's whole entries vector in one transaction.
///
/// The `replace_skill_queue` shape (design section 5.3): inside one
/// `unchecked_transaction`, verify the plan belongs to the character
/// (`0` rows → `false`, nothing written), DELETE its entries, INSERT
/// `entries` at `sort_position` 0..n, and stamp the plan's
/// `updated_at`. Add, remove and reorder are all this one function
/// called with the full new vector (invariant `I3` makes that safe
/// and makes reorder atomic for free). Calls `validate_plan` on the
/// assembled plan before writing anything.
pub fn replace_skill_plan_entries(
    conn: &rusqlite::Connection,
    character_id: i64,
    plan_id: i64,
    entries: &[SkillPlanEntry],
    now: &str,
) -> AppResult<bool> {
    tracing::debug!(
        "[PLANS] replace_skill_plan_entries character_id={} plan_id={} count={}",
        character_id,
        plan_id,
        entries.len()
    );
    let tx = conn.unchecked_transaction()?;
    let existing: Option<(String, String, String, String)> = tx
        .query_row(
            "SELECT name, description, created_at, updated_at FROM skill_plans \
             WHERE character_id = ?1 AND plan_id = ?2",
            params![character_id, plan_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((name, description, created_at, _old_updated)) = existing else {
        // Dropping `tx` without commit rolls back; nothing written.
        return Ok(false);
    };
    let candidate = SkillPlan {
        plan_id,
        character_id,
        name,
        description,
        created_at,
        updated_at: now.to_string(),
        entries: entries.to_vec(),
    };
    if let Err(err) = validate_plan(&candidate) {
        return Err(AppError::Message(err.to_string()));
    }
    tx.execute(
        "DELETE FROM skill_plan_entries WHERE character_id = ?1 AND plan_id = ?2",
        params![character_id, plan_id],
    )?;
    insert_plan_entries(&tx, character_id, plan_id, entries)?;
    tx.execute(
        "UPDATE skill_plans SET updated_at = ?3 WHERE character_id = ?1 AND plan_id = ?2",
        params![character_id, plan_id, now],
    )?;
    tx.commit()?;
    Ok(true)
}

fn insert_plan_entries(
    tx: &rusqlite::Transaction<'_>,
    character_id: i64,
    plan_id: i64,
    entries: &[SkillPlanEntry],
) -> AppResult<()> {
    let mut stmt = tx.prepare(
            "INSERT INTO skill_plan_entries (character_id, plan_id, sort_position, skill_id, target_level) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
    for (index, entry) in entries.iter().enumerate() {
        stmt.execute(params![
            character_id,
            plan_id,
            index as i64,
            entry.skill_id,
            entry.target_level
        ])?;
    }
    Ok(())
}

/// Delete one plan and its entries in one transaction (entries first,
/// then the plan row — the Flutter delete order). Returns `false`
/// when the plan row did not exist for that character.
pub fn delete_skill_plan(
    conn: &rusqlite::Connection,
    character_id: i64,
    plan_id: i64,
) -> AppResult<bool> {
    tracing::debug!(
        "[PLANS] delete_skill_plan character_id={} plan_id={}",
        character_id,
        plan_id
    );
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM skill_plan_entries WHERE character_id = ?1 AND plan_id = ?2",
        params![character_id, plan_id],
    )?;
    let changed = tx.execute(
        "DELETE FROM skill_plans WHERE character_id = ?1 AND plan_id = ?2",
        params![character_id, plan_id],
    )?;
    tx.commit()?;
    Ok(changed > 0)
}

/// List one character's plans, most-recently-updated-first, each with
/// its entries in `sort_position` order (design section 5.3). Two
/// queries (plans, then all their entries) assembled in memory; entry
/// rows whose plan vanished between the queries are dropped
/// defensively.
pub fn list_skill_plans(
    conn: &rusqlite::Connection,
    character_id: i64,
) -> AppResult<Vec<SkillPlan>> {
    tracing::debug!("[PLANS] listing local skill plans");
    let mut plans: Vec<SkillPlan> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT plan_id, character_id, name, description, created_at, updated_at \
             FROM skill_plans WHERE character_id = ?1 \
             ORDER BY updated_at DESC, plan_id DESC",
        )?;
        let rows = stmt.query_map(params![character_id], |row| {
            Ok(SkillPlan {
                plan_id: row.get(0)?,
                character_id: row.get(1)?,
                name: row.get(2)?,
                description: row.get(3)?,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
                entries: Vec::new(),
            })
        })?;
        for row in rows {
            plans.push(row?);
        }
    }
    if plans.is_empty() {
        return Ok(plans);
    }
    let mut index_by_id: std::collections::HashMap<i64, usize> = std::collections::HashMap::new();
    for (index, plan) in plans.iter().enumerate() {
        index_by_id.insert(plan.plan_id, index);
    }
    let mut stmt = conn.prepare(
        "SELECT plan_id, skill_id, target_level FROM skill_plan_entries \
         WHERE character_id = ?1 ORDER BY plan_id, sort_position",
    )?;
    let rows = stmt.query_map(params![character_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i32>(2)?,
        ))
    })?;
    let mut skipped_invalid = 0usize;
    for row in rows {
        let (plan_id, skill_id, target_level) = row?;
        // Stored rows are validated again on read: a hand-corrupted
        // entry (target outside 1..=5, or a duplicate skill) must
        // never render as valid. App write paths already validate,
        // so this only fires on out-of-band database edits.
        if !(1..=5).contains(&target_level) {
            skipped_invalid += 1;
            continue;
        }
        if let Some(index) = index_by_id.get(&plan_id).copied() {
            if plans[index].entries.iter().any(|e| e.skill_id == skill_id) {
                skipped_invalid += 1;
                continue;
            }
            plans[index].entries.push(SkillPlanEntry {
                skill_id,
                target_level,
            });
        }
        // Entry rows whose plan vanished between the queries are
        // dropped defensively: they cannot occur under the single
        // Mutex<Connection> the shell holds.
    }
    if skipped_invalid > 0 {
        tracing::warn!(
            "[PLANS] skipped invalid stored plan entries character_id={} count={}",
            character_id,
            skipped_invalid
        );
    }
    Ok(plans)
}

// ---------------------------------------------------------------------------
// Wallet
// ---------------------------------------------------------------------------

pub fn set_wallet_balance(conn: &rusqlite::Connection, row: &WalletBalanceRow) -> AppResult<()> {
    tracing::debug!(
        "[WALLET] set_wallet_balance character_id={}",
        row.character_id
    );
    conn.execute(
        "INSERT INTO wallet_balances (character_id, balance, updated_at) \
         VALUES (?1, ?2, ?3) ON CONFLICT(character_id) DO UPDATE SET \
           balance=excluded.balance, updated_at=excluded.updated_at",
        params![row.character_id, row.balance, now_iso()],
    )?;
    Ok(())
}

pub fn wallet_balance(conn: &rusqlite::Connection, character_id: i64) -> AppResult<Option<f64>> {
    tracing::debug!("[WALLET] wallet_balance character_id={}", character_id);
    let balance = conn
        .query_row(
            "SELECT balance FROM wallet_balances WHERE character_id = ?1",
            params![character_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(balance)
}

/// Combined ISK across every stored character (dashboard wealth card).
pub fn combined_wallet_balance(conn: &rusqlite::Connection) -> AppResult<f64> {
    tracing::debug!("[WALLET] combined_wallet_balance entry");
    let total: f64 = conn.query_row(
        "SELECT COALESCE(SUM(balance), 0) FROM wallet_balances",
        [],
        |r| r.get(0),
    )?;
    Ok(total)
}

pub fn upsert_journal(conn: &rusqlite::Connection, rows: &[WalletJournalRow]) -> AppResult<()> {
    tracing::debug!("[WALLET] upsert_journal count={}", rows.len());
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO wallet_journal \
             (id, character_id, amount, balance, date, description, ref_type, \
              first_party_id, second_party_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT(character_id, id) DO UPDATE SET \
               amount=excluded.amount, \
               balance=excluded.balance, date=excluded.date, \
               description=excluded.description, ref_type=excluded.ref_type, \
               first_party_id=excluded.first_party_id, \
               second_party_id=excluded.second_party_id",
        )?;
        for row in rows {
            stmt.execute(params![
                row.id,
                row.character_id,
                row.amount,
                row.balance,
                row.date,
                row.description,
                row.ref_type,
                row.first_party_id,
                row.second_party_id
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn journal_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WalletJournalRow> {
    Ok(WalletJournalRow {
        id: row.get(0)?,
        character_id: row.get(1)?,
        amount: row.get(2)?,
        balance: row.get(3)?,
        date: row.get(4)?,
        description: row.get(5)?,
        ref_type: row.get(6)?,
        first_party_id: row.get(7)?,
        second_party_id: row.get(8)?,
    })
}

const JOURNAL_COLS: &str =
    "id, character_id, amount, balance, date, description, ref_type, first_party_id, second_party_id";

/// Journal rows for one character, newest first.
pub fn list_journal(
    conn: &rusqlite::Connection,
    character_id: i64,
) -> AppResult<Vec<WalletJournalRow>> {
    tracing::debug!("[WALLET] list_journal character_id={}", character_id);
    let mut stmt = conn.prepare(&format!(
        "SELECT {JOURNAL_COLS} FROM wallet_journal WHERE character_id = ?1 \
         ORDER BY date DESC, id DESC"
    ))?;
    let rows = stmt.query_map(params![character_id], journal_from_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Journal rows since `since` (ISO date text), newest first — the 7/30/90
/// day wallet filters pass their own cutoff.
pub fn list_journal_since(
    conn: &rusqlite::Connection,
    character_id: i64,
    since: &str,
) -> AppResult<Vec<WalletJournalRow>> {
    tracing::debug!(
        "[WALLET] list_journal_since character_id={} since={}",
        character_id,
        since
    );
    let mut stmt = conn.prepare(&format!(
        "SELECT {JOURNAL_COLS} FROM wallet_journal \
         WHERE character_id = ?1 AND date >= ?2 ORDER BY date DESC, id DESC"
    ))?;
    let rows = stmt.query_map(params![character_id, since], journal_from_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Highest journal id stored for a character; ESI journal paging uses
/// `from_id` below this instead of refetching known pages.
pub fn max_journal_id(conn: &rusqlite::Connection, character_id: i64) -> AppResult<Option<i64>> {
    tracing::debug!("[WALLET] max_journal_id character_id={}", character_id);
    let max: Option<i64> = conn.query_row(
        "SELECT MAX(id) FROM wallet_journal WHERE character_id = ?1",
        params![character_id],
        |r| r.get(0),
    )?;
    Ok(max)
}

/// Daily income/expense/net over the last `days` days, oldest first
/// (dashboard 30-day wallet trend).
pub fn wallet_daily_trend(
    conn: &rusqlite::Connection,
    character_id: i64,
    days: i64,
) -> AppResult<Vec<WalletDayRow>> {
    tracing::debug!(
        "[WALLET] wallet_daily_trend character_id={} days={}",
        character_id,
        days
    );
    let since = cutoff_day(days.max(0));
    let mut stmt = conn.prepare(
        "SELECT substr(date, 1, 10) AS day, \
           COALESCE(SUM(CASE WHEN amount > 0 THEN amount END), 0), \
           COALESCE(SUM(CASE WHEN amount < 0 THEN amount END), 0), \
           COALESCE(SUM(amount), 0) \
         FROM wallet_journal WHERE character_id = ?1 AND date >= ?2 \
         GROUP BY day ORDER BY day",
    )?;
    let rows = stmt.query_map(params![character_id, since], |row| {
        Ok(WalletDayRow {
            day: row.get(0)?,
            income: row.get(1)?,
            expense: row.get(2)?,
            net: row.get(3)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Journal totals by `ref_type` over the last `days` days, largest
/// absolute movement first (wallet analytics summary).
pub fn wallet_ref_type_totals(
    conn: &rusqlite::Connection,
    character_id: i64,
    days: i64,
) -> AppResult<Vec<RefTypeTotalRow>> {
    tracing::debug!(
        "[WALLET] wallet_ref_type_totals character_id={} days={}",
        character_id,
        days
    );
    let since = cutoff_day(days.max(0));
    let mut stmt = conn.prepare(
        "SELECT ref_type, COALESCE(SUM(amount), 0), COUNT(*) FROM wallet_journal \
         WHERE character_id = ?1 AND date >= ?2 GROUP BY ref_type \
         ORDER BY ABS(SUM(amount)) DESC",
    )?;
    let rows = stmt.query_map(params![character_id, since], |row| {
        Ok(RefTypeTotalRow {
            ref_type: row.get(0)?,
            total: row.get(1)?,
            entries: row.get(2)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn upsert_transactions(
    conn: &rusqlite::Connection,
    rows: &[WalletTransactionRow],
) -> AppResult<()> {
    tracing::debug!("[WALLET] upsert_transactions count={}", rows.len());
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO wallet_transactions \
             (transaction_id, character_id, journal_ref_id, date, type_id, quantity, \
              unit_price, is_buy, is_personal, client_id, location_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
             ON CONFLICT(character_id, transaction_id) DO UPDATE SET \
               journal_ref_id=excluded.journal_ref_id, date=excluded.date, \
               type_id=excluded.type_id, quantity=excluded.quantity, \
               unit_price=excluded.unit_price, is_buy=excluded.is_buy, \
               is_personal=excluded.is_personal, client_id=excluded.client_id, \
               location_id=excluded.location_id",
        )?;
        for row in rows {
            stmt.execute(params![
                row.transaction_id,
                row.character_id,
                row.journal_ref_id,
                row.date,
                row.type_id,
                row.quantity,
                row.unit_price,
                row.is_buy as i64,
                row.is_personal as i64,
                row.client_id,
                row.location_id
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Market transactions for one character, newest first.
pub fn list_transactions(
    conn: &rusqlite::Connection,
    character_id: i64,
) -> AppResult<Vec<WalletTransactionRow>> {
    tracing::debug!("[WALLET] list_transactions character_id={}", character_id);
    let mut stmt = conn.prepare(
        "SELECT transaction_id, character_id, journal_ref_id, date, type_id, quantity, \
         unit_price, is_buy, is_personal, client_id, location_id \
         FROM wallet_transactions WHERE character_id = ?1 \
         ORDER BY date DESC, transaction_id DESC",
    )?;
    let rows = stmt.query_map(params![character_id], |row| {
        let is_buy: i64 = row.get(7)?;
        let is_personal: i64 = row.get(8)?;
        Ok(WalletTransactionRow {
            transaction_id: row.get(0)?,
            character_id: row.get(1)?,
            journal_ref_id: row.get(2)?,
            date: row.get(3)?,
            type_id: row.get(4)?,
            quantity: row.get(5)?,
            unit_price: row.get(6)?,
            is_buy: is_buy != 0,
            is_personal: is_personal != 0,
            client_id: row.get(9)?,
            location_id: row.get(10)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn replace_loyalty(
    conn: &rusqlite::Connection,
    character_id: i64,
    rows: &[LoyaltyRow],
) -> AppResult<()> {
    tracing::debug!(
        "[WALLET] replace_loyalty character_id={} count={}",
        character_id,
        rows.len()
    );
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM loyalty_points WHERE character_id = ?1",
        params![character_id],
    )?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO loyalty_points (character_id, corporation_id, loyalty_points) \
             VALUES (?1, ?2, ?3)",
        )?;
        for row in rows {
            stmt.execute(params![
                character_id,
                row.corporation_id,
                row.loyalty_points
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn list_loyalty(conn: &rusqlite::Connection, character_id: i64) -> AppResult<Vec<LoyaltyRow>> {
    tracing::debug!("[WALLET] list_loyalty character_id={}", character_id);
    let mut stmt = conn.prepare(
        "SELECT character_id, corporation_id, loyalty_points FROM loyalty_points \
         WHERE character_id = ?1 ORDER BY loyalty_points DESC",
    )?;
    let rows = stmt.query_map(params![character_id], |row| {
        Ok(LoyaltyRow {
            character_id: row.get(0)?,
            corporation_id: row.get(1)?,
            loyalty_points: row.get(2)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Universe names (persistent ID -> name cache)
// ---------------------------------------------------------------------------

pub fn upsert_universe_names(
    conn: &rusqlite::Connection,
    rows: &[UniverseNameRow],
) -> AppResult<()> {
    tracing::debug!("[DB] upsert_universe_names count={}", rows.len());
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO universe_names (id, name, category) VALUES (?1, ?2, ?3) \
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, category=excluded.category",
        )?;
        for row in rows {
            // Never persist an empty name: it would render as a blank cell
            // instead of the Unknown fallback.
            if row.name.is_empty() {
                continue;
            }
            stmt.execute(params![row.id, row.name, row.category])?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn get_universe_name(
    conn: &rusqlite::Connection,
    id: i64,
) -> AppResult<Option<UniverseNameRow>> {
    tracing::debug!("[DB] get_universe_name id={}", id);
    let row = conn
        .query_row(
            "SELECT id, name, category FROM universe_names WHERE id = ?1",
            params![id],
            |r| {
                Ok(UniverseNameRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    category: r.get(2)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// Batch lookup for the name resolver: returns only the ids that are
/// already persisted, in one query. Missing ids are simply absent.
pub fn get_universe_names(
    conn: &rusqlite::Connection,
    ids: &[i64],
) -> AppResult<Vec<UniverseNameRow>> {
    tracing::debug!("[DB] get_universe_names count={}", ids.len());
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // Chunked to stay far below SQLite's bound-variable limit.
    let mut out = Vec::new();
    for chunk in ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql =
            format!("SELECT id, name, category FROM universe_names WHERE id IN ({placeholders})");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
            Ok(UniverseNameRow {
                id: r.get(0)?,
                name: r.get(1)?,
                category: r.get(2)?,
            })
        })?;
        for row in rows {
            out.push(row?);
        }
    }
    tracing::debug!(
        "[DB] get_universe_names hits={} requested={}",
        out.len(),
        ids.len()
    );
    Ok(out)
}

/// Every persisted name (resolver hydration at startup).
pub fn list_universe_names(conn: &rusqlite::Connection) -> AppResult<Vec<UniverseNameRow>> {
    tracing::debug!("[DB] list_universe_names entry");
    let mut stmt = conn.prepare("SELECT id, name, category FROM universe_names")?;
    let rows = stmt.query_map([], |r| {
        Ok(UniverseNameRow {
            id: r.get(0)?,
            name: r.get(1)?,
            category: r.get(2)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Case-insensitive substring search over persisted names (UI search box).
pub fn search_universe_names(
    conn: &rusqlite::Connection,
    query: &str,
    limit: i64,
) -> AppResult<Vec<UniverseNameRow>> {
    tracing::debug!("[DB] search_universe_names query_len={}", query.len());
    let pattern = format!("%{query}%");
    let mut stmt = conn.prepare(
        "SELECT id, name, category FROM universe_names \
         WHERE name LIKE ?1 COLLATE NOCASE ORDER BY name LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![pattern, limit], |r| {
        Ok(UniverseNameRow {
            id: r.get(0)?,
            name: r.get(1)?,
            category: r.get(2)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

pub fn get_setting(conn: &rusqlite::Connection, key: &str) -> AppResult<Option<String>> {
    tracing::debug!("[DB] get_setting key={}", key);
    let value = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value)
}

pub fn set_setting(conn: &rusqlite::Connection, key: &str, value: &str) -> AppResult<()> {
    // Setting values are never logged: a future setting could hold
    // something sensitive, and the key alone is enough to debug flow.
    tracing::debug!("[DB] set_setting key={}", key);
    conn.execute(
        "INSERT INTO app_settings (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub fn delete_setting(conn: &rusqlite::Connection, key: &str) -> AppResult<()> {
    tracing::debug!("[DB] delete_setting key={}", key);
    conn.execute("DELETE FROM app_settings WHERE key = ?1", params![key])?;
    Ok(())
}

// ---------------------------------------------------------------------------
// ESI payload cache with expiry
// ---------------------------------------------------------------------------

/// Store a raw ESI payload under `cache_key` for `ttl_secs`. Callers build
/// keys from endpoint + character id (never from tokens).
pub fn cache_put(
    conn: &rusqlite::Connection,
    cache_key: &str,
    payload_json: &str,
    ttl_secs: i64,
) -> AppResult<()> {
    tracing::debug!(
        "[DB] cache_put key={} ttl_secs={} bytes={}",
        cache_key,
        ttl_secs,
        payload_json.len()
    );
    let fetched = now_unix();
    conn.execute(
        "INSERT INTO esi_cache (cache_key, payload_json, fetched_at, expires_at) \
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT(cache_key) DO UPDATE SET \
           payload_json=excluded.payload_json, fetched_at=excluded.fetched_at, \
           expires_at=excluded.expires_at",
        params![cache_key, payload_json, fetched, fetched + ttl_secs.max(0)],
    )?;
    Ok(())
}

/// Cached payload when present and unexpired. An expired row is deleted
/// and reported as a miss, so stale data can never be shown as fresh.
pub fn cache_get(conn: &rusqlite::Connection, cache_key: &str) -> AppResult<Option<String>> {
    tracing::debug!("[DB] cache_get key={}", cache_key);
    let row: Option<(String, i64)> = conn
        .query_row(
            "SELECT payload_json, expires_at FROM esi_cache WHERE cache_key = ?1",
            params![cache_key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match row {
        None => Ok(None),
        Some((payload, expires_at)) => {
            if expires_at > now_unix() {
                Ok(Some(payload))
            } else {
                tracing::debug!("[DB] cache_get expired key={}", cache_key);
                conn.execute(
                    "DELETE FROM esi_cache WHERE cache_key = ?1",
                    params![cache_key],
                )?;
                Ok(None)
            }
        }
    }
}

/// Seconds until `cache_key` expires (negative/None when absent or stale).
pub fn cache_expires_in(conn: &rusqlite::Connection, cache_key: &str) -> AppResult<Option<i64>> {
    tracing::debug!("[DB] cache_expires_in key={}", cache_key);
    let expires: Option<i64> = conn
        .query_row(
            "SELECT expires_at FROM esi_cache WHERE cache_key = ?1",
            params![cache_key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(expires.map(|e| e - now_unix()))
}

/// Delete every expired payload; returns how many rows were removed.
pub fn cache_prune_expired(conn: &rusqlite::Connection) -> AppResult<usize> {
    tracing::debug!("[DB] cache_prune_expired entry");
    let removed = conn.execute(
        "DELETE FROM esi_cache WHERE expires_at <= ?1",
        params![now_unix()],
    )?;
    tracing::debug!("[DB] cache_prune_expired removed={}", removed);
    Ok(removed)
}

pub(crate) fn get_cached_dynamic_item(
    conn: &rusqlite::Connection,
    type_id: i64,
    item_id: i64,
) -> AppResult<Option<DynamicItem>> {
    tracing::debug!("[DB] reading rolled module cache");
    let payload: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM dynamic_item_cache WHERE type_id = ?1 AND item_id = ?2",
            params![type_id, item_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(
        payload.and_then(|payload| match serde_json::from_str(&payload) {
            Ok(item) => Some(item),
            Err(_) => {
                tracing::debug!("[DB] ignoring invalid rolled module cache entry");
                None
            }
        }),
    )
}

pub(crate) fn upsert_cached_dynamic_item(
    conn: &rusqlite::Connection,
    type_id: i64,
    item_id: i64,
    item: &DynamicItem,
) -> AppResult<()> {
    tracing::debug!("[DB] writing rolled module cache");
    let payload = serde_json::to_string(item)?;
    conn.execute(
        "INSERT INTO dynamic_item_cache (type_id, item_id, payload_json) VALUES (?1, ?2, ?3) \
         ON CONFLICT(type_id, item_id) DO UPDATE SET payload_json = excluded.payload_json",
        params![type_id, item_id, payload],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Token metadata (never token values)
// ---------------------------------------------------------------------------

/// Whether two space-separated scope strings name the same SET.
/// Order-insensitive so an ordinary same-scope token refresh is
/// never misread as a grant change.
fn same_scope_set(a: &str, b: &str) -> bool {
    let set_a: std::collections::HashSet<&str> = a.split_whitespace().collect();
    let set_b: std::collections::HashSet<&str> = b.split_whitespace().collect();
    set_a == set_b
}

pub fn set_token_meta(conn: &rusqlite::Connection, row: &TokenMetaRow) -> AppResult<()> {
    tracing::debug!(
        count = row.scopes.split_whitespace().count(),
        "[AUTH] updating granted scopes"
    );
    // Corporation grant generation (card #649): bumped in the SAME
    // transaction whenever the granted scope SET changes (first
    // grant counts). An ordinary same-subject/same-scope token
    // refresh lands an identical set and so preserves the
    // generation, per corporation-module.md section 5.2. The
    // generation fences every corp_cache row; this hook is the
    // single deterministic place where a grant change lands.
    let tx = conn.unchecked_transaction()?;
    let previous_scopes: Option<String> = tx
        .query_row(
            "SELECT scopes FROM token_meta WHERE character_id = ?1",
            params![row.character_id],
            |r| r.get(0),
        )
        .optional()?;
    let grant_changed = match &previous_scopes {
        None => true,
        Some(previous) => !same_scope_set(previous, &row.scopes),
    };
    tx.execute(
        "INSERT INTO token_meta (character_id, scopes, expires_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT(character_id) DO UPDATE SET \
           scopes=excluded.scopes, expires_at=excluded.expires_at, \
           updated_at=excluded.updated_at",
        params![row.character_id, row.scopes, row.expires_at, now_iso()],
    )?;
    if grant_changed {
        if let Some(previous) = previous_scopes {
            super::coverage::purge_lost_scopes(&tx, row.character_id, &previous, &row.scopes)?;
        }
        tx.execute(
            "INSERT INTO corp_grant_generations (character_id, generation, updated_at) \
             VALUES (?1, 1, ?2) ON CONFLICT(character_id) DO UPDATE SET \
               generation = generation + 1, updated_at = excluded.updated_at",
            params![row.character_id, now_iso()],
        )?;
        // Scope reduction / grant change purge (spec section
        // 5.3): payloads and revocations stamped under any
        // earlier generation are deleted in this same
        // transaction, never left on disk behind the fence
        // (card #649 repair).
        let new_generation: i64 = tx.query_row(
            "SELECT generation FROM corp_grant_generations WHERE character_id = ?1",
            params![row.character_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "DELETE FROM corp_cache \
             WHERE character_id = ?1 AND grant_generation < ?2",
            params![row.character_id, new_generation],
        )?;
        tx.execute(
            "DELETE FROM corp_revocations \
             WHERE character_id = ?1 AND grant_generation < ?2",
            params![row.character_id, new_generation],
        )?;
        tracing::debug!(
            "[CORP] grant generation advanced character_id={} generation={}",
            row.character_id,
            new_generation
        );
    }
    tx.commit()?;
    Ok(())
}

pub fn get_token_meta(
    conn: &rusqlite::Connection,
    character_id: i64,
) -> AppResult<Option<TokenMetaRow>> {
    tracing::debug!("[AUTH] checking stored permissions");
    let row = conn
        .query_row(
            "SELECT character_id, scopes, expires_at FROM token_meta \
             WHERE character_id = ?1",
            params![character_id],
            |r| {
                Ok(TokenMetaRow {
                    character_id: r.get(0)?,
                    scopes: r.get(1)?,
                    expires_at: r.get(2)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

pub fn delete_token_meta(conn: &rusqlite::Connection, character_id: i64) -> AppResult<()> {
    tracing::debug!("[AUTH] deleting token metadata");
    conn.execute(
        "DELETE FROM token_meta WHERE character_id = ?1",
        params![character_id],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Corporation authority + cache (card #649). Raw SQL only; every
// decision (lease, fencing, revocation precedence) lives in
// `crate::corporation::authority`. Every read below filters on BOTH
// fence keys and every write stamps BOTH; there is deliberately no
// unscoped "all corporation data" escape hatch.
// ---------------------------------------------------------------------------

/// Current grant generation for a character (0 when no grant has
/// ever landed, e.g. a character added before #649 that has not
/// reauthorized since).
pub fn corp_grant_generation(conn: &rusqlite::Connection, character_id: i64) -> AppResult<i64> {
    tracing::debug!("[CORP] checking grant generation");
    let generation: Option<i64> = conn
        .query_row(
            "SELECT generation FROM corp_grant_generations WHERE character_id = ?1",
            params![character_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(generation.unwrap_or(0))
}

/// Explicitly advance the grant generation (the shell's login
/// and step-up landings: an explicit same-character
/// reauthorization bumps even when the returned scope set
/// happens to be unchanged, per spec section 5.2). The bump
/// purges every earlier-generation cache row and revocation
/// for the character in the same transaction, so a successful
/// re-login can never leave a panel stuck Denied and stale
/// private payloads never linger on disk (card #649 repair).
pub fn advance_corp_grant_generation(
    conn: &rusqlite::Connection,
    character_id: i64,
) -> AppResult<i64> {
    tracing::debug!(
        "[CORP] advance_corp_grant_generation character_id={}",
        character_id
    );
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO corp_grant_generations (character_id, generation, updated_at) \
         VALUES (?1, 1, ?2) ON CONFLICT(character_id) DO UPDATE SET \
           generation = generation + 1, updated_at = excluded.updated_at",
        params![character_id, now_iso()],
    )?;
    let new_generation: i64 = tx.query_row(
        "SELECT generation FROM corp_grant_generations WHERE character_id = ?1",
        params![character_id],
        |r| r.get(0),
    )?;
    tx.execute(
        "DELETE FROM corp_cache \
         WHERE character_id = ?1 AND grant_generation < ?2",
        params![character_id, new_generation],
    )?;
    tx.execute(
        "DELETE FROM corp_revocations \
         WHERE character_id = ?1 AND grant_generation < ?2",
        params![character_id, new_generation],
    )?;
    tx.commit()?;
    Ok(new_generation)
}

/// One fenced corporation cache row. `payload_json` is the exact
/// serialized panel payload (money already reduced to integer
/// minor units); timestamps are unix seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpCacheRow {
    pub character_id: i64,
    pub grant_generation: i64,
    pub capability: String,
    pub payload_json: String,
    pub fetched_at: i64,
    pub validated_at: i64,
}

/// Store (or replace) one capability payload under both fence keys.
pub fn upsert_corp_cache(conn: &rusqlite::Connection, row: &CorpCacheRow) -> AppResult<()> {
    tracing::debug!(
        "[CORP] upsert_corp_cache character_id={} generation={} capability={} bytes={}",
        row.character_id,
        row.grant_generation,
        row.capability,
        row.payload_json.len()
    );
    conn.execute(
        "INSERT INTO corp_cache \
           (character_id, grant_generation, capability, payload_json, fetched_at, validated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT(character_id, grant_generation, capability) DO UPDATE SET \
           payload_json = excluded.payload_json, \
           fetched_at = excluded.fetched_at, \
           validated_at = excluded.validated_at",
        params![
            row.character_id,
            row.grant_generation,
            row.capability,
            row.payload_json,
            row.fetched_at,
            row.validated_at
        ],
    )?;
    Ok(())
}

/// Read one fenced payload. Both fence keys filter: a row stamped
/// for any other character or generation is invisible here.
pub fn get_corp_cache(
    conn: &rusqlite::Connection,
    character_id: i64,
    grant_generation: i64,
    capability: &str,
) -> AppResult<Option<CorpCacheRow>> {
    tracing::debug!(
        "[CORP] get_corp_cache generation={} capability={}",
        grant_generation,
        capability
    );
    let row = conn
        .query_row(
            "SELECT character_id, grant_generation, capability, payload_json, \
                    fetched_at, validated_at FROM corp_cache \
             WHERE character_id = ?1 AND grant_generation = ?2 AND capability = ?3",
            params![character_id, grant_generation, capability],
            |r| {
                Ok(CorpCacheRow {
                    character_id: r.get(0)?,
                    grant_generation: r.get(1)?,
                    capability: r.get(2)?,
                    payload_json: r.get(3)?,
                    fetched_at: r.get(4)?,
                    validated_at: r.get(5)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// Every fenced payload for one (character, generation), in
/// capability-key order. Rows of any other owner never appear.
pub fn list_corp_cache(
    conn: &rusqlite::Connection,
    character_id: i64,
    grant_generation: i64,
) -> AppResult<Vec<CorpCacheRow>> {
    tracing::debug!(
        "[CORP] list_corp_cache character_id={} generation={}",
        character_id,
        grant_generation
    );
    let mut stmt = conn.prepare(
        "SELECT character_id, grant_generation, capability, payload_json, \
                fetched_at, validated_at FROM corp_cache \
         WHERE character_id = ?1 AND grant_generation = ?2 ORDER BY capability",
    )?;
    let rows = stmt
        .query_map(params![character_id, grant_generation], |r| {
            Ok(CorpCacheRow {
                character_id: r.get(0)?,
                grant_generation: r.get(1)?,
                capability: r.get(2)?,
                payload_json: r.get(3)?,
                fetched_at: r.get(4)?,
                validated_at: r.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Revoke one capability for one (character, generation) after an
/// endpoint 403, and purge its protected payload in the same
/// transaction: a denied capability must not keep stale rows
/// readable behind the revocation marker.
pub fn revoke_corp_capability(
    conn: &rusqlite::Connection,
    character_id: i64,
    grant_generation: i64,
    capability: &str,
    revoked_at: i64,
) -> AppResult<()> {
    tracing::debug!(
        "[CORP] revoke_corp_capability character_id={} generation={} capability={}",
        character_id,
        grant_generation,
        capability
    );
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO corp_revocations (character_id, grant_generation, capability, revoked_at) \
         VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT(character_id, grant_generation, capability) DO UPDATE SET \
           revoked_at = excluded.revoked_at",
        params![character_id, grant_generation, capability, revoked_at],
    )?;
    tx.execute(
        "DELETE FROM corp_cache \
         WHERE character_id = ?1 AND grant_generation = ?2 AND capability = ?3",
        params![character_id, grant_generation, capability],
    )?;
    tx.commit()?;
    Ok(())
}

/// Remove one revocation marker after a successful explicit
/// Check access probe (card #649 repair). Cache rows are not
/// touched: the probe's fresh payload is published separately.
pub fn clear_corp_revocation(
    conn: &rusqlite::Connection,
    character_id: i64,
    grant_generation: i64,
    capability: &str,
) -> AppResult<()> {
    tracing::debug!(
        "[CORP] clear_corp_revocation character_id={} generation={} capability={}",
        character_id,
        grant_generation,
        capability
    );
    conn.execute(
        "DELETE FROM corp_revocations \
         WHERE character_id = ?1 AND grant_generation = ?2 AND capability = ?3",
        params![character_id, grant_generation, capability],
    )?;
    Ok(())
}

/// Revoked capability keys for one (character, generation).
pub fn list_corp_revocations(
    conn: &rusqlite::Connection,
    character_id: i64,
    grant_generation: i64,
) -> AppResult<Vec<String>> {
    tracing::debug!(
        "[CORP] list_corp_revocations generation={}",
        grant_generation
    );
    let mut stmt = conn.prepare(
        "SELECT capability FROM corp_revocations \
         WHERE character_id = ?1 AND grant_generation = ?2 ORDER BY capability",
    )?;
    let keys = stmt
        .query_map(params![character_id, grant_generation], |r| r.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    Ok(keys)
}

// ---------------------------------------------------------------------------
// Combat AAR reports (#641): frozen evidence + editable candidates
// ---------------------------------------------------------------------------

/// One stored AAR report row. `evidence_at_generation` is
/// the frozen JSON snapshot from generation time.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AarReportRow {
    pub report_id: i64,
    pub character_id: i64,
    pub encounter_key: String,
    pub evidence_at_generation: String,
    pub report_json: String,
    pub created_at: i64,
}

/// Insert one AAR report, freezing `evidence_json` at
/// insert. An existing `(character_id, encounter_key)`
/// report keeps its original frozen evidence byte for
/// byte; only `report_json` refreshes (re-analysis text),
/// so no later write can rewrite history. Returns the
/// report id either way.
pub fn save_aar_report(
    conn: &rusqlite::Connection,
    character_id: i64,
    encounter_key: &str,
    evidence_json: &str,
    report_json: &str,
    created_at: i64,
) -> AppResult<i64> {
    tracing::debug!(
        "[AAR] save_aar_report character_id={} encounter_key={}",
        character_id,
        encounter_key
    );
    conn.execute(
        "INSERT INTO aar_reports \
         (character_id, encounter_key, evidence_at_generation, report_json, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(character_id, encounter_key) \
         DO UPDATE SET report_json = excluded.report_json",
        params![
            character_id,
            encounter_key,
            evidence_json,
            report_json,
            created_at
        ],
    )?;
    let report_id: i64 = conn.query_row(
        "SELECT report_id FROM aar_reports WHERE character_id = ?1 AND encounter_key = ?2",
        params![character_id, encounter_key],
        |row| row.get(0),
    )?;
    Ok(report_id)
}

/// Load one stored AAR report by character + encounter key.
pub fn get_aar_report(
    conn: &rusqlite::Connection,
    character_id: i64,
    encounter_key: &str,
) -> AppResult<Option<AarReportRow>> {
    tracing::debug!(
        "[AAR] get_aar_report character_id={} encounter_key={}",
        character_id,
        encounter_key
    );
    let row = conn
        .query_row(
            "SELECT report_id, character_id, encounter_key, evidence_at_generation, \
             report_json, created_at FROM aar_reports \
             WHERE character_id = ?1 AND encounter_key = ?2",
            params![character_id, encounter_key],
            |row| {
                Ok(AarReportRow {
                    report_id: row.get(0)?,
                    character_id: row.get(1)?,
                    encounter_key: row.get(2)?,
                    evidence_at_generation: row.get(3)?,
                    report_json: row.get(4)?,
                    created_at: row.get(5)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// Upsert one candidate comparison fit. Writes ONLY to
/// `aar_candidates`; the parent report's frozen evidence
/// column is structurally out of reach from here.
pub fn save_aar_candidate(
    conn: &rusqlite::Connection,
    report_id: i64,
    candidate_key: &str,
    candidate_json: &str,
    updated_at: i64,
) -> AppResult<()> {
    tracing::debug!(
        "[AAR] save_aar_candidate report_id={} candidate_key={}",
        report_id,
        candidate_key
    );
    conn.execute(
        "INSERT INTO aar_candidates (report_id, candidate_key, candidate_json, updated_at) \
         VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT(report_id, candidate_key) \
         DO UPDATE SET candidate_json = excluded.candidate_json, \
                       updated_at = excluded.updated_at",
        params![report_id, candidate_key, candidate_json, updated_at],
    )?;
    Ok(())
}

/// Persist ONE coaching generation atomically (#641
/// repair): report row and its complete candidate set
/// commit or roll back together in a single transaction,
/// and the exact evidence summary the model was sent is
/// frozen alongside THAT generation's report text — the
/// stored pair always describes the same run. Stale
/// candidate rows from an earlier generation (higher
/// `candidate-N` keys) are pruned inside the same
/// transaction. Comparison edits after generation still
/// go through [`save_aar_candidate`], which structurally
/// cannot reach `evidence_at_generation`. Generation
/// writes must use this function, never the report-only
/// upsert plus loose candidate writes.
pub fn save_aar_report_with_candidates(
    conn: &rusqlite::Connection,
    character_id: i64,
    encounter_key: &str,
    evidence_json: &str,
    report_json: &str,
    candidates: &[(String, String)],
    created_at: i64,
) -> AppResult<i64> {
    tracing::debug!(
        "[AAR] save_aar_report_with_candidates character_id={} encounter_key={} candidates={}",
        character_id,
        encounter_key,
        candidates.len()
    );
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO aar_reports \
         (character_id, encounter_key, evidence_at_generation, report_json, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(character_id, encounter_key) \
         DO UPDATE SET evidence_at_generation = excluded.evidence_at_generation, \
                       report_json = excluded.report_json, \
                       created_at = excluded.created_at",
        params![
            character_id,
            encounter_key,
            evidence_json,
            report_json,
            created_at
        ],
    )?;
    let report_id: i64 = tx.query_row(
        "SELECT report_id FROM aar_reports WHERE character_id = ?1 AND encounter_key = ?2",
        params![character_id, encounter_key],
        |row| row.get(0),
    )?;
    tx.execute(
        "DELETE FROM aar_candidates WHERE report_id = ?1",
        params![report_id],
    )?;
    for (candidate_key, candidate_json) in candidates {
        tx.execute(
            "INSERT INTO aar_candidates (report_id, candidate_key, candidate_json, updated_at) \
             VALUES (?1, ?2, ?3, ?4)",
            params![report_id, candidate_key, candidate_json, created_at],
        )?;
    }
    tx.commit()?;
    Ok(report_id)
}

/// List candidate keys + payloads for one report, key order.
pub fn list_aar_candidates(
    conn: &rusqlite::Connection,
    report_id: i64,
) -> AppResult<Vec<(String, String)>> {
    tracing::debug!("[AAR] list_aar_candidates report_id={}", report_id);
    let mut stmt = conn.prepare(
        "SELECT candidate_key, candidate_json FROM aar_candidates \
         WHERE report_id = ?1 ORDER BY candidate_key",
    )?;
    let rows = stmt
        .query_map(params![report_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

// ---------------------------------------------------------------------------
// AI Pantry advisor reports (#644): validated-report cache by snapshot hash
// ---------------------------------------------------------------------------

/// One cached advisor report row. `payload_json` is the
/// serialized validated `AdvisorReport`; readers re-run the
/// hallucination guard against the current snapshot before
/// displaying, so a stale or tampered row can never render.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AiPantryReportRow {
    pub snapshot_sha256: String,
    pub model_id: Option<String>,
    pub created_at: Option<i64>,
    pub payload_json: Option<String>,
}

/// Insert or replace the cached report for one snapshot
/// fingerprint. Callers persist only guard-validated live
/// reports; demo mode never reaches here.
pub fn save_ai_pantry_report(
    conn: &rusqlite::Connection,
    snapshot_sha256: &str,
    model_id: &str,
    created_at: i64,
    payload_json: &str,
) -> AppResult<()> {
    tracing::debug!("[AI] save_ai_pantry_report snapshot_cached=true");
    conn.execute(
        "INSERT INTO ai_pantry_reports \
         (snapshot_sha256, model_id, created_at, payload_json) \
         VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT(snapshot_sha256) \
         DO UPDATE SET model_id = excluded.model_id, \
                       created_at = excluded.created_at, \
                       payload_json = excluded.payload_json",
        params![snapshot_sha256, model_id, created_at, payload_json],
    )?;
    // Bound the cache (#644 repair): market refreshes
    // churn snapshot keys quickly, so keep only the
    // latest 50 reports by creation time.
    conn.execute(
        "DELETE FROM ai_pantry_reports WHERE snapshot_sha256 NOT IN \
         (SELECT snapshot_sha256 FROM ai_pantry_reports \
          ORDER BY created_at DESC, snapshot_sha256 ASC LIMIT 50)",
        [],
    )?;
    Ok(())
}

/// Load the cached report for one snapshot fingerprint.
pub fn get_ai_pantry_report(
    conn: &rusqlite::Connection,
    snapshot_sha256: &str,
) -> AppResult<Option<AiPantryReportRow>> {
    tracing::debug!("[AI] get_ai_pantry_report cache_lookup=true");
    let row = conn
        .query_row(
            "SELECT snapshot_sha256, model_id, created_at, payload_json \
             FROM ai_pantry_reports WHERE snapshot_sha256 = ?1",
            params![snapshot_sha256],
            |row| {
                Ok(AiPantryReportRow {
                    snapshot_sha256: row.get(0)?,
                    model_id: row.get(1)?,
                    created_at: row.get(2)?,
                    payload_json: row.get(3)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::db;

    fn char_row(id: i64, name: &str, active: bool) -> CharacterRow {
        CharacterRow {
            character_id: id,
            name: name.to_string(),
            corporation_id: 1000166,
            alliance_id: Some(99000001),
            is_active: active,
        }
    }

    #[test]
    fn character_roundtrip_upsert_and_active_switch() {
        let conn = db::open_in_memory().expect("db opens");
        upsert_character(&conn, &char_row(2, "Beta", false)).expect("upsert beta");
        upsert_character(&conn, &char_row(1, "Alpha", true)).expect("upsert alpha");
        let listed = list_characters(&conn).expect("list");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].name, "Alpha");
        assert_eq!(
            active_character(&conn)
                .expect("active")
                .expect("one active")
                .character_id,
            1
        );
        set_active_character(&conn, 2).expect("switch active");
        assert_eq!(
            active_character(&conn)
                .expect("active")
                .expect("one active")
                .character_id,
            2
        );
        // Upsert updates in place instead of duplicating.
        upsert_character(&conn, &char_row(1, "Alpha Renamed", false)).expect("re-upsert");
        assert_eq!(character_count(&conn).expect("count"), 2);
        assert_eq!(
            get_character(&conn, 1).expect("get").expect("row").name,
            "Alpha Renamed"
        );
    }

    #[test]
    fn delete_character_cascades_to_child_tables() {
        let conn = db::open_in_memory().expect("db opens");
        upsert_character(&conn, &char_row(7, "Doomed", true)).expect("upsert");
        set_wallet_balance(
            &conn,
            &WalletBalanceRow {
                character_id: 7,
                balance: 42.0,
            },
        )
        .expect("balance");
        set_token_meta(
            &conn,
            &TokenMetaRow {
                character_id: 7,
                scopes: "publicData".to_string(),
                expires_at: 123,
            },
        )
        .expect("token meta");
        assert!(delete_character(&conn, 7).expect("delete"));
        assert!(!delete_character(&conn, 7).expect("second delete"));
        assert_eq!(wallet_balance(&conn, 7).expect("balance read"), None);
        assert_eq!(get_token_meta(&conn, 7).expect("meta read"), None);
    }

    #[test]
    fn skill_queue_replace_is_atomic_and_ordered() {
        let conn = db::open_in_memory().expect("db opens");
        let rows = vec![
            SkillQueueRow {
                character_id: 1,
                queue_position: 1,
                skill_id: 3301,
                finished_level: 4,
                start_date: None,
                finish_date: Some("2026-11-20T00:00:00Z".to_string()),
            },
            SkillQueueRow {
                character_id: 1,
                queue_position: 0,
                skill_id: 3300,
                finished_level: 5,
                start_date: Some("2026-11-15T00:00:00Z".to_string()),
                finish_date: Some("2026-11-18T00:00:00Z".to_string()),
            },
        ];
        replace_skill_queue(&conn, 1, &rows).expect("replace");
        let listed = list_skill_queue(&conn, 1).expect("list");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].skill_id, 3300);
        replace_skill_queue(&conn, 1, &[]).expect("replace empty");
        assert!(list_skill_queue(&conn, 1).expect("list").is_empty());
    }

    #[test]
    fn wallet_aggregates_match_seeded_rows() {
        let conn = db::open_in_memory().expect("db opens");
        let today = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let journal = vec![
            WalletJournalRow {
                id: 1,
                character_id: 9,
                amount: 100.0,
                balance: 100.0,
                date: today.clone(),
                ref_type: "bounty".to_string(),
                ..Default::default()
            },
            WalletJournalRow {
                id: 2,
                character_id: 9,
                amount: -30.0,
                balance: 70.0,
                date: today.clone(),
                ref_type: "market".to_string(),
                ..Default::default()
            },
        ];
        upsert_journal(&conn, &journal).expect("journal upsert");
        assert_eq!(max_journal_id(&conn, 9).expect("max"), Some(2));
        let trend = wallet_daily_trend(&conn, 9, 30).expect("trend");
        assert_eq!(trend.len(), 1);
        assert_eq!(trend[0].income, 100.0);
        assert_eq!(trend[0].expense, -30.0);
        assert_eq!(trend[0].net, 70.0);
        let totals = wallet_ref_type_totals(&conn, 9, 30).expect("totals");
        assert_eq!(totals[0].ref_type, "bounty");
        assert_eq!(totals[0].total, 100.0);
        // Re-upserting the same journal id updates rather than duplicates.
        upsert_journal(&conn, &journal).expect("journal re-upsert");
        assert_eq!(list_journal(&conn, 9).expect("list").len(), 2);
    }

    #[test]
    fn universe_names_batch_and_search() {
        let conn = db::open_in_memory().expect("db opens");
        upsert_universe_names(
            &conn,
            &[
                UniverseNameRow {
                    id: 34,
                    name: "Tritanium".to_string(),
                    category: "inventory_type".to_string(),
                },
                UniverseNameRow {
                    id: 60003760,
                    name: "Jita IV - Moon 4".to_string(),
                    category: "station".to_string(),
                },
                UniverseNameRow {
                    id: 99,
                    name: String::new(),
                    category: "inventory_type".to_string(),
                },
            ],
        )
        .expect("upsert names");
        let hits = get_universe_names(&conn, &[34, 42, 60003760]).expect("batch");
        assert_eq!(hits.len(), 2);
        // Empty names are never persisted.
        assert_eq!(get_universe_name(&conn, 99).expect("get"), None);
        let found = search_universe_names(&conn, "jita", 10).expect("search");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, 60003760);
    }

    #[test]
    fn esi_cache_expiry_and_prune() {
        let conn = db::open_in_memory().expect("db opens");
        cache_put(&conn, "skills:1", "{}", 3600).expect("put fresh");
        cache_put(&conn, "wallet:1", "[]", 0).expect("put already-stale");
        assert_eq!(
            cache_get(&conn, "skills:1").expect("get"),
            Some("{}".to_string())
        );
        assert_eq!(cache_get(&conn, "wallet:1").expect("get stale"), None);
        cache_put(&conn, "wallet:1", "[]", 0).expect("put stale again");
        assert_eq!(cache_prune_expired(&conn).expect("prune"), 1);
        assert!(
            cache_expires_in(&conn, "skills:1")
                .expect("ttl")
                .expect("present")
                > 0
        );
    }

    #[test]
    fn settings_roundtrip() {
        let conn = db::open_in_memory().expect("db opens");
        assert_eq!(get_setting(&conn, "startup_view").expect("get"), None);
        set_setting(&conn, "startup_view", "wallet").expect("set");
        set_setting(&conn, "startup_view", "skills").expect("overwrite");
        assert_eq!(
            get_setting(&conn, "startup_view").expect("get"),
            Some("skills".to_string())
        );
        delete_setting(&conn, "startup_view").expect("delete");
        assert_eq!(get_setting(&conn, "startup_view").expect("get"), None);
    }

    // T12: skill_plan_round_trip_preserves_order_and_text (design section 12).
    #[test]
    fn skill_plan_round_trip_preserves_order_and_text() {
        let conn = db::open_in_memory().expect("db opens");
        let plan_id = create_skill_plan(&conn, 90000001, "PvP", "warm-up", "2026-11-15T00:00:00Z")
            .expect("create");
        assert!(plan_id > 0);
        let entries = vec![
            SkillPlanEntry {
                skill_id: 3300,
                target_level: 5,
            },
            SkillPlanEntry {
                skill_id: 3301,
                target_level: 4,
            },
            SkillPlanEntry {
                skill_id: 3302,
                target_level: 3,
            },
        ];
        assert!(replace_skill_plan_entries(
            &conn,
            90000001,
            plan_id,
            &entries,
            "2026-11-15T01:00:00Z"
        )
        .expect("replace"));
        let listed = list_skill_plans(&conn, 90000001).expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].plan_id, plan_id);
        assert_eq!(listed[0].name, "PvP");
        assert_eq!(listed[0].description, "warm-up");
        assert_eq!(listed[0].created_at, "2026-11-15T00:00:00Z");
        assert_eq!(listed[0].updated_at, "2026-11-15T01:00:00Z");
        assert_eq!(listed[0].entries, entries);

        // Second replace: reordered plus one removed.
        let reordered = vec![
            SkillPlanEntry {
                skill_id: 3302,
                target_level: 3,
            },
            SkillPlanEntry {
                skill_id: 3300,
                target_level: 5,
            },
        ];
        assert!(replace_skill_plan_entries(
            &conn,
            90000001,
            plan_id,
            &reordered,
            "2026-11-15T02:00:00Z"
        )
        .expect("replace reordered"));
        let listed = list_skill_plans(&conn, 90000001).expect("list again");
        assert_eq!(listed[0].entries, reordered);
        assert_eq!(listed[0].updated_at, "2026-11-15T02:00:00Z");

        // Update-text renames (stamps updated_at).
        assert!(update_skill_plan_text(
            &conn,
            90000001,
            plan_id,
            "PvP Elite",
            "warm-up",
            "2026-11-15T03:00:00Z"
        )
        .expect("rename"));
        let listed = list_skill_plans(&conn, 90000001).expect("list renamed");
        assert_eq!(listed[0].name, "PvP Elite");
        assert_eq!(listed[0].updated_at, "2026-11-15T03:00:00Z");

        // Delete removes plan and entries; entry count is directly 0.
        assert!(delete_skill_plan(&conn, 90000001, plan_id).expect("delete"));
        assert!(!delete_skill_plan(&conn, 90000001, plan_id).expect("second delete"));
        assert!(list_skill_plans(&conn, 90000001)
            .expect("list empty")
            .is_empty());
        let orphan_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM skill_plan_entries", [], |r| r.get(0))
            .expect("entries count");
        assert_eq!(orphan_count, 0);
    }

    // T13: skill_plans_are_isolated_per_character (design section 12).
    #[test]
    fn list_skill_plans_skips_corrupted_stored_entries() {
        // Reviewer finding F1: rows written out-of-band (direct
        // SQL) with targets outside 1..=5 must never render as
        // valid; the read path filters them and keeps good rows.
        let conn = db::open_in_memory().expect("db opens");
        upsert_character(&conn, &char_row(42, "Alpha", true)).expect("char");
        let plan_id =
            create_skill_plan(&conn, 42, "Plan", "", "2026-11-17T00:00:00Z").expect("create");
        assert!(replace_skill_plan_entries(
            &conn,
            42,
            plan_id,
            &[SkillPlanEntry {
                skill_id: 3300,
                target_level: 5
            }],
            "2026-11-17T00:00:00Z",
        )
        .expect("entries"));
        conn.execute(
            "INSERT INTO skill_plan_entries
             (character_id, plan_id, sort_position, skill_id, target_level)
             VALUES (42, ?1, 1, 3301, 6), (42, ?1, 2, 3302, 0)",
            rusqlite::params![plan_id],
        )
        .expect("insert corrupt rows directly");
        let plans = list_skill_plans(&conn, 42).expect("list");
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].entries.len(), 1, "corrupt entries filtered");
        assert_eq!(plans[0].entries[0].skill_id, 3300);
        assert_eq!(plans[0].entries[0].target_level, 5);
    }

    #[test]
    fn skill_plans_are_isolated_per_character() {
        let conn = db::open_in_memory().expect("db opens");
        upsert_character(&conn, &char_row(1, "Alpha", true)).expect("char 1");
        upsert_character(&conn, &char_row(2, "Beta", false)).expect("char 2");
        let plan_one =
            create_skill_plan(&conn, 1, "One", "", "2026-11-15T00:00:00Z").expect("plan one");
        let plan_two =
            create_skill_plan(&conn, 2, "Two", "", "2026-11-15T00:00:00Z").expect("plan two");
        assert!(replace_skill_plan_entries(
            &conn,
            1,
            plan_one,
            &[SkillPlanEntry {
                skill_id: 3300,
                target_level: 5
            }],
            "2026-11-15T01:00:00Z",
        )
        .expect("entries one"));
        assert!(replace_skill_plan_entries(
            &conn,
            2,
            plan_two,
            &[SkillPlanEntry {
                skill_id: 3301,
                target_level: 3
            }],
            "2026-11-15T01:00:00Z",
        )
        .expect("entries two"));
        assert_eq!(list_skill_plans(&conn, 1).expect("list one").len(), 1);
        assert_eq!(list_skill_plans(&conn, 2).expect("list two").len(), 1);
        assert_eq!(
            list_skill_plans(&conn, 1).expect("list one")[0].plan_id,
            plan_one
        );
        assert_eq!(
            list_skill_plans(&conn, 2).expect("list two")[0].plan_id,
            plan_two
        );

        // Wrong-character writes return false and change nothing.
        assert!(
            !update_skill_plan_text(&conn, 2, plan_one, "Hijack", "", "2026-11-15T02:00:00Z")
                .expect("wrong-char rename")
        );
        assert!(!replace_skill_plan_entries(
            &conn,
            2,
            plan_one,
            &[SkillPlanEntry {
                skill_id: 9999,
                target_level: 1
            }],
            "2026-11-15T02:00:00Z",
        )
        .expect("wrong-char replace"));
        assert!(!delete_skill_plan(&conn, 2, plan_one).expect("wrong-char delete"));
        let still = list_skill_plans(&conn, 1).expect("list one after wrong-char");
        assert_eq!(still[0].name, "One");
        assert_eq!(
            still[0].entries,
            vec![SkillPlanEntry {
                skill_id: 3300,
                target_level: 5
            }]
        );

        // delete_character(1) removes character 1's plans and entries
        // and leaves character 2's intact (extends the existing cascade
        // test's shape).
        assert!(delete_character(&conn, 1).expect("delete char 1"));
        assert!(list_skill_plans(&conn, 1)
            .expect("list one gone")
            .is_empty());
        let remaining = list_skill_plans(&conn, 2).expect("list two intact");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].plan_id, plan_two);
        assert_eq!(
            remaining[0].entries,
            vec![SkillPlanEntry {
                skill_id: 3301,
                target_level: 3
            }]
        );
    }

    // T14: skill_plan_writes_validate_before_storing (design section 12).
    #[test]
    fn fit_training_gap_local_save_is_atomic_idempotent_and_keeps_queue_and_pilot() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        for id in [1, 2] {
            upsert_character(
                &conn,
                &CharacterRow {
                    character_id: id,
                    is_active: id == 1,
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let queued = [SkillQueueRow {
            character_id: 2,
            skill_id: 7,
            finished_level: 3,
            ..Default::default()
        }];
        replace_skill_queue(&conn, 2, &queued).unwrap();
        let missing = SkillPlanEntry {
            skill_id: 8,
            target_level: 3,
        };
        let save = |entries: &[SkillPlanEntry]| {
            save_fit_plan(&conn, 2, "Scout", entries, "2026-11-15T12:00:00Z")
        };
        assert!(save(&[missing.clone(), missing.clone()]).is_err());
        assert!(list_skill_plans(&conn, 2).unwrap().is_empty());
        let first = save(std::slice::from_ref(&missing)).unwrap();
        assert_eq!(save(std::slice::from_ref(&missing)).unwrap(), first);
        let saved = list_skill_plans(&conn, 2).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].entries, [missing]);
        assert!(list_skill_plans(&conn, 1).unwrap().is_empty());
        assert_eq!(list_skill_queue(&conn, 2).unwrap(), queued);
        assert_eq!(active_character(&conn).unwrap().unwrap().character_id, 1);
    }

    #[test]
    fn skill_plan_writes_validate_before_storing() {
        let conn = db::open_in_memory().expect("db opens");
        let plan_id =
            create_skill_plan(&conn, 90000001, "PvP", "", "2026-11-15T00:00:00Z").expect("create");
        assert!(replace_skill_plan_entries(
            &conn,
            90000001,
            plan_id,
            &[SkillPlanEntry {
                skill_id: 3300,
                target_level: 5
            }],
            "2026-11-15T01:00:00Z",
        )
        .expect("valid entries"));

        // Duplicate-skill entries are Err and store nothing: the prior
        // entries survive verbatim.
        let duplicates = vec![
            SkillPlanEntry {
                skill_id: 3300,
                target_level: 5,
            },
            SkillPlanEntry {
                skill_id: 3300,
                target_level: 3,
            },
        ];
        assert!(replace_skill_plan_entries(
            &conn,
            90000001,
            plan_id,
            &duplicates,
            "2026-11-15T02:00:00Z"
        )
        .is_err());
        assert_eq!(
            list_skill_plans(&conn, 90000001).expect("list after dup")[0].entries,
            vec![SkillPlanEntry {
                skill_id: 3300,
                target_level: 5
            }]
        );

        // Out-of-range target is Err and stores nothing.
        let bad_target = vec![SkillPlanEntry {
            skill_id: 3301,
            target_level: 6,
        }];
        assert!(replace_skill_plan_entries(
            &conn,
            90000001,
            plan_id,
            &bad_target,
            "2026-11-15T03:00:00Z"
        )
        .is_err());
        assert_eq!(
            list_skill_plans(&conn, 90000001).expect("list after bad target")[0].entries,
            vec![SkillPlanEntry {
                skill_id: 3300,
                target_level: 5
            }]
        );

        // Empty-name create is Err and stores nothing.
        assert!(create_skill_plan(&conn, 90000001, "   ", "", "2026-11-15T04:00:00Z").is_err());
        assert_eq!(
            list_skill_plans(&conn, 90000001)
                .expect("list after bad create")
                .len(),
            1
        );
    }

    // T15: skill_plans_list_most_recently_updated_first (design section 12).
    #[test]
    fn skill_plans_list_most_recently_updated_first() {
        let conn = db::open_in_memory().expect("db opens");
        let older =
            create_skill_plan(&conn, 90000001, "Older", "", "2026-11-15T00:00:00Z").expect("older");
        let newer =
            create_skill_plan(&conn, 90000001, "Newer", "", "2026-11-15T01:00:00Z").expect("newer");
        let listed = list_skill_plans(&conn, 90000001).expect("list newest first");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].plan_id, newer);
        assert_eq!(listed[1].plan_id, older);

        // Touching the older via replace-entries with a later `now`
        // moves it first.
        assert!(
            replace_skill_plan_entries(&conn, 90000001, older, &[], "2026-11-15T02:00:00Z")
                .expect("touch older")
        );
        let touched = list_skill_plans(&conn, 90000001).expect("list after touch");
        assert_eq!(touched[0].plan_id, older);
        assert_eq!(touched[1].plan_id, newer);

        // Equal timestamps fall back to higher plan_id first.
        let conn2 = db::open_in_memory().expect("db opens");
        let first = create_skill_plan(&conn2, 90000001, "First", "", "2026-11-15T00:00:00Z")
            .expect("first");
        let second = create_skill_plan(&conn2, 90000001, "Second", "", "2026-11-15T00:00:00Z")
            .expect("second");
        let listed2 = list_skill_plans(&conn2, 90000001).expect("list tiebreak");
        assert_eq!(listed2.len(), 2);
        assert_eq!(listed2[0].plan_id, second);
        assert_eq!(listed2[1].plan_id, first);
    }

    #[test]
    fn shared_journal_and_transaction_ids_do_not_collide_across_characters() {
        let conn = db::open_in_memory().expect("db opens");
        upsert_journal(
            &conn,
            &[WalletJournalRow {
                id: 777,
                character_id: 1,
                amount: -50.0,
                balance: 950.0,
                date: "2026-11-15T00:00:00Z".to_string(),
                description: "Transfer".to_string(),
                ref_type: "player_donation".to_string(),
                first_party_id: Some(1),
                second_party_id: Some(2),
            }],
        )
        .expect("j1");
        upsert_journal(
            &conn,
            &[WalletJournalRow {
                id: 777,
                character_id: 2,
                amount: 50.0,
                balance: 250.0,
                date: "2026-11-15T00:00:00Z".to_string(),
                description: "Transfer".to_string(),
                ref_type: "player_donation".to_string(),
                first_party_id: Some(1),
                second_party_id: Some(2),
            }],
        )
        .expect("j2");
        assert_eq!(list_journal(&conn, 1).expect("read j1")[0].amount, -50.0);
        assert_eq!(list_journal(&conn, 2).expect("read j2")[0].amount, 50.0);

        upsert_transactions(
            &conn,
            &[WalletTransactionRow {
                transaction_id: 888,
                character_id: 1,
                journal_ref_id: 777,
                date: "2026-11-15T00:00:00Z".to_string(),
                type_id: 34,
                quantity: 100,
                unit_price: 5.0,
                is_buy: true,
                is_personal: true,
                client_id: 2,
                location_id: 60003760,
            }],
        )
        .expect("t1");
        upsert_transactions(
            &conn,
            &[WalletTransactionRow {
                transaction_id: 888,
                character_id: 2,
                journal_ref_id: 777,
                date: "2026-11-15T00:00:00Z".to_string(),
                type_id: 34,
                quantity: 100,
                unit_price: 5.0,
                is_buy: false,
                is_personal: true,
                client_id: 1,
                location_id: 60003760,
            }],
        )
        .expect("t2");
        assert!(list_transactions(&conn, 1).expect("read t1")[0].is_buy);
        assert!(!list_transactions(&conn, 2).expect("read t2")[0].is_buy);
    }

    #[test]
    fn ai_pantry_report_cache_round_trips_and_replaces_by_snapshot_hash() {
        let conn = db::open_in_memory().expect("db opens");
        assert_eq!(get_ai_pantry_report(&conn, "missing").expect("miss"), None);
        save_ai_pantry_report(&conn, "hash-a", "model-1", 100, "{\"v\":1}").expect("save");
        let row = get_ai_pantry_report(&conn, "hash-a")
            .expect("read")
            .expect("row present");
        assert_eq!(row.model_id.as_deref(), Some("model-1"));
        assert_eq!(row.created_at, Some(100));
        assert_eq!(row.payload_json.as_deref(), Some("{\"v\":1}"));
        save_ai_pantry_report(&conn, "hash-a", "model-2", 200, "{\"v\":2}").expect("replace");
        let row = get_ai_pantry_report(&conn, "hash-a")
            .expect("read replaced")
            .expect("row present");
        assert_eq!(row.model_id.as_deref(), Some("model-2"));
        assert_eq!(row.payload_json.as_deref(), Some("{\"v\":2}"));
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM ai_pantry_reports", [], |r| r.get(0))
            .expect("count");
        assert_eq!(count, 1, "one row per snapshot fingerprint");
        // Pruning (#644 repair): 55 more snapshots keep
        // only the latest 50 by created_at.
        for i in 0..55 {
            save_ai_pantry_report(&conn, &format!("hash-{i:02}"), "model-1", 1_000 + i, "{}")
                .expect("save many");
        }
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM ai_pantry_reports", [], |r| r.get(0))
            .expect("count after prune");
        assert_eq!(count, 50);
        assert!(get_ai_pantry_report(&conn, "hash-54")
            .expect("newest kept")
            .is_some());
        assert!(get_ai_pantry_report(&conn, "hash-a")
            .expect("oldest pruned")
            .is_none());
    }
}
