//! Loss replacement rows (#697): one row per stored combat report.
//!
//! Every statement here writes only to `aar_loss_replacements`, with one
//! exception. Binding a kill report to a fight that has no stored report
//! yet inserts that report row, once, with `ON CONFLICT DO NOTHING`. A
//! report row that already exists is never updated from this module, so
//! its frozen `evidence_at_generation` stays byte for byte what it was
//! through importing, importing again, repricing and editing the draft.
//!
//! Rows are fenced by pilot: every read and write names the pilot, and a
//! write that matches no row is an error rather than a silent no-op.
//!
//! Spares held for a loss are a Stockpile station plan. Which plan belongs
//! to which loss is recorded in `aar_loss_holds`, in the same transaction
//! that writes the plan. A plan is released for a loss only through that
//! row. The row goes when the plan is released from anywhere, so a plan
//! number that is used again is never taken for the old hold.

use crate::error::{AppError, AppResult};
use crate::names::NameResolver;
use crate::pantry::readiness::{Reservation, StationDraft, StationPlan};
use crate::pantry::PantrySnapshot;
use crate::storage::repositories;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

/// One stored loss. The four payloads are JSON owned by the app layer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stored {
    pub report_id: i64,
    /// The fight this loss was bound to, by its stable key.
    pub encounter_key: String,
    pub loss_json: String,
    pub plan_json: String,
    pub recovered_json: String,
    pub draft_json: String,
    /// The number of the Stockpile plan that holds this loss's spares.
    pub held: Option<i64>,
}

fn missing() -> AppError {
    AppError::Message("Loss record unavailable for this pilot".into())
}

fn changed() -> AppError {
    AppError::Message("Stock or reservations changed. Review the plan again.".into())
}

const COLUMNS: &str = "SELECT l.report_id, r.encounter_key, l.loss_json, l.plan_json,
     l.recovered_json, l.draft_json, h.plan_number
     FROM aar_loss_replacements l
     JOIN aar_reports r USING(report_id)
     LEFT JOIN aar_loss_holds h
       ON h.report_id = l.report_id AND h.character_id = l.character_id
     WHERE l.character_id = ?1 AND r.character_id = ?1";

fn stored(row: &rusqlite::Row<'_>) -> rusqlite::Result<Stored> {
    Ok(Stored {
        report_id: row.get(0)?,
        encounter_key: row.get(1)?,
        loss_json: row.get(2)?,
        plan_json: row.get(3)?,
        recovered_json: row.get(4)?,
        draft_json: row.get(5)?,
        held: row.get(6)?,
    })
}

fn read(conn: &Connection, pilot: i64, encounter_key: &str) -> AppResult<Option<Stored>> {
    Ok(conn
        .query_row(
            &format!("{COLUMNS} AND r.encounter_key = ?2"),
            params![pilot, encounter_key],
            stored,
        )
        .optional()?)
}

/// The loss stored for one pilot's fight, if any.
pub fn load(conn: &Connection, pilot: i64, encounter_key: &str) -> AppResult<Option<Stored>> {
    tracing::debug!("[AAR] loading loss record");
    read(conn, pilot, encounter_key)
}

/// One pilot's stored loss by its report, whether or not the fight is
/// still in the session's log. This is how a loss is reached after a
/// restart.
pub fn open(conn: &Connection, pilot: i64, report_id: i64) -> AppResult<Option<Stored>> {
    tracing::debug!("[AAR] opening stored loss record");
    Ok(conn
        .query_row(
            &format!("{COLUMNS} AND l.report_id = ?2"),
            params![pilot, report_id],
            stored,
        )
        .optional()?)
}

/// Every loss one pilot has on record, newest first: the report and the
/// stored loss.
pub fn list(conn: &Connection, pilot: i64) -> AppResult<Vec<(i64, String)>> {
    let mut query = conn.prepare(
        "SELECT report_id, loss_json FROM aar_loss_replacements
         WHERE character_id = ?1 ORDER BY updated_at DESC, report_id DESC LIMIT 200",
    )?;
    let rows = query.query_map([pilot], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The plan number that holds one loss's spares, read from the ownership
/// row and nowhere else.
pub fn held(conn: &Connection, pilot: i64, report_id: i64) -> AppResult<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT h.plan_number FROM aar_loss_holds h
             JOIN aar_loss_replacements l USING(report_id)
             WHERE h.report_id = ?1 AND h.character_id = ?2 AND l.character_id = ?2",
            params![report_id, pilot],
            |row| row.get(0),
        )
        .optional()?)
}

/// The plan number a hold for this loss must use: the one it already
/// owns, or the first number past every plan the pilot has.
pub fn hold_number(conn: &Connection, pilot: i64, report_id: i64) -> AppResult<i64> {
    if let Some(number) = held(conn, pilot, report_id)? {
        return Ok(number);
    }
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(plan_number), 0) + 1 FROM station_plans WHERE character_id = ?1",
        [pilot],
        |row| row.get(0),
    )?)
}

/// The loss's reship plan and recoveries, written with a hold.
#[derive(Debug, Clone, Copy)]
pub struct Saved<'a> {
    pub plan: &'a str,
    pub recovered: &'a str,
    pub now: i64,
}

/// Inside a transaction: the plan number is this loss's own, or free.
/// Then record that the loss owns it and rewrite the loss's plan.
fn own_plan(
    tx: &Connection,
    pilot: i64,
    report_id: i64,
    number: i64,
    write_plan: impl FnOnce() -> AppResult<()>,
    saved: Saved<'_>,
) -> AppResult<()> {
    let free = match held(tx, pilot, report_id)? {
        Some(own) => own == number,
        None => !tx
            .prepare("SELECT 1 FROM station_plans WHERE character_id = ?1 AND plan_number = ?2")?
            .exists(params![pilot, number])?,
    };
    if !free {
        return Err(changed());
    }
    // Rewriting the plan removes the old ownership row with it.
    write_plan()?;
    tx.execute(
        "INSERT INTO aar_loss_holds(report_id, character_id, plan_number) VALUES (?1, ?2, ?3)",
        params![report_id, pilot, number],
    )?;
    save_plan(tx, pilot, report_id, saved.plan, saved.recovered, saved.now)
}

/// Reserve the spares for one loss.
///
/// One transaction writes the Stockpile plan, the row that says this loss
/// owns it, and the loss's reship plan. Either all three are written or
/// none is. The plan number must be the one this loss already owns or a
/// number no plan uses. Returns the reservations as stored.
#[allow(clippy::too_many_arguments)]
pub fn hold(
    conn: &Connection,
    pilot: i64,
    report_id: i64,
    draft: &StationDraft,
    snapshot: &PantrySnapshot,
    expected: &[Reservation],
    names: &NameResolver,
    saved: Saved<'_>,
) -> AppResult<Vec<Reservation>> {
    if draft.plan.pilot != pilot {
        return Err(missing());
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    own_plan(
        &tx,
        pilot,
        report_id,
        draft.plan.number,
        || repositories::reserve_station_plan_in(&tx, draft, snapshot, expected, names, false),
        saved,
    )?;
    let ledger = repositories::station_reservations(&tx)?;
    tx.commit()?;
    tracing::debug!("[PANTRY] held spares for one loss in one transaction");
    Ok(ledger)
}

/// Release the plan that holds one loss's spares.
///
/// Returns `None`, and changes nothing, when no ownership row says this
/// loss owns a plan: the plan was released elsewhere, or its number now
/// belongs to something else.
pub fn release(
    conn: &Connection,
    pilot: i64,
    report_id: i64,
    expected: &[Reservation],
) -> AppResult<Option<Vec<Reservation>>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let Some(number) = held(&tx, pilot, report_id)? else {
        return Ok(None);
    };
    if repositories::station_reservations(&tx)? != expected
        || tx.execute(
            "DELETE FROM station_plans WHERE character_id = ?1 AND plan_number = ?2",
            params![pilot, number],
        )? != 1
    {
        return Err(changed());
    }
    let ledger = repositories::station_reservations(&tx)?;
    tx.commit()?;
    tracing::debug!("[PANTRY] released the plan one loss owned");
    Ok(Some(ledger))
}

fn recipe(plan: &StationPlan) -> AppResult<String> {
    Ok(serde_json::to_string(plan)?)
}

/// Demo keeps reservations in memory. This mirrors them into the demo's
/// own in-memory database, so that ownership rows follow the same rules
/// there: a plan that left the list, or changed, takes its row with it.
pub fn demo_sync(conn: &Connection, ledger: &[Reservation]) -> AppResult<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let known: Vec<(i64, i64, String)> = {
        let mut query =
            tx.prepare("SELECT character_id, plan_number, recipe FROM station_plans")?;
        let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (pilot, number, stored) in known {
        let mut kept = false;
        for entry in ledger {
            kept |= entry.plan.key() == (pilot, number) && recipe(&entry.plan)? == stored;
        }
        if !kept {
            tx.execute(
                "DELETE FROM station_plans WHERE character_id = ?1 AND plan_number = ?2",
                params![pilot, number],
            )?;
        }
    }
    for entry in ledger {
        let (pilot, number) = entry.plan.key();
        tx.execute(
            "INSERT OR IGNORE INTO characters(character_id) VALUES (?1)",
            [pilot],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO station_plans(character_id, plan_number, recipe)
             VALUES (?1, ?2, ?3)",
            params![pilot, number, recipe(&entry.plan)?],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// The demo form of [`hold`]: the plan itself lives in memory, and only
/// its mirror row, the ownership row and the loss's plan are written.
/// Call [`demo_sync`] first.
pub fn demo_hold(
    conn: &Connection,
    pilot: i64,
    report_id: i64,
    plan: &StationPlan,
    saved: Saved<'_>,
) -> AppResult<()> {
    if plan.pilot != pilot {
        return Err(missing());
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let text = recipe(plan)?;
    own_plan(
        &tx,
        pilot,
        report_id,
        plan.number,
        || {
            tx.execute(
                "DELETE FROM station_plans WHERE character_id = ?1 AND plan_number = ?2",
                params![pilot, plan.number],
            )?;
            tx.execute(
                "INSERT INTO station_plans(character_id, plan_number, recipe) VALUES (?1, ?2, ?3)",
                params![pilot, plan.number, text],
            )?;
            Ok(())
        },
        saved,
    )?;
    tx.commit()?;
    Ok(())
}

/// The demo form of [`release`]: returns the number of the plan this
/// loss owned, now forgotten here, for the caller to take out of the
/// in-memory list. `None` when the loss owns no plan. Call
/// [`demo_sync`] first.
pub fn demo_release(conn: &Connection, pilot: i64, report_id: i64) -> AppResult<Option<i64>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let Some(number) = held(&tx, pilot, report_id)? else {
        return Ok(None);
    };
    tx.execute(
        "DELETE FROM station_plans WHERE character_id = ?1 AND plan_number = ?2",
        params![pilot, number],
    )?;
    tx.commit()?;
    Ok(Some(number))
}

/// Bind a kill report to one fight.
///
/// A fight with no stored report gets one, frozen with `evidence_if_new`.
/// A fight that already has a report keeps it untouched. Binding the same
/// kill report again changes nothing. Binding a different one replaces
/// the loss and forgets the recoveries confirmed for the old one, since
/// they were counted against other drops. The plan and the draft stay,
/// so the spares already held and the request already written are not
/// duplicated.
pub fn bind(
    conn: &Connection,
    pilot: i64,
    encounter_key: &str,
    evidence_if_new: &str,
    loss_json: &str,
    now: i64,
) -> AppResult<Stored> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO aar_reports
         (character_id, encounter_key, evidence_at_generation, report_json, created_at)
         VALUES (?1, ?2, ?3, '', ?4)
         ON CONFLICT(character_id, encounter_key) DO NOTHING",
        params![pilot, encounter_key, evidence_if_new, now],
    )?;
    let report_id: i64 = tx.query_row(
        "SELECT report_id FROM aar_reports WHERE character_id = ?1 AND encounter_key = ?2",
        params![pilot, encounter_key],
        |row| row.get(0),
    )?;
    let known: Option<String> = tx
        .query_row(
            "SELECT loss_json FROM aar_loss_replacements
             WHERE report_id = ?1 AND character_id = ?2",
            params![report_id, pilot],
            |row| row.get(0),
        )
        .optional()?;
    match known {
        Some(known) if known == loss_json => {}
        Some(_) => {
            tx.execute(
                "UPDATE aar_loss_replacements
                 SET loss_json = ?3, recovered_json = '', updated_at = ?4
                 WHERE report_id = ?1 AND character_id = ?2",
                params![report_id, pilot, loss_json, now],
            )?;
        }
        None => {
            tx.execute(
                "INSERT INTO aar_loss_replacements
                 (report_id, character_id, loss_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![report_id, pilot, loss_json, now],
            )?;
        }
    }
    let stored = read(&tx, pilot, encounter_key)?.ok_or_else(missing)?;
    tx.commit()?;
    tracing::debug!("[AAR] bound kill report to a stored fight");
    Ok(stored)
}

/// Rewrite the reship plan and the confirmed recoveries in place.
pub fn save_plan(
    conn: &Connection,
    pilot: i64,
    report_id: i64,
    plan_json: &str,
    recovered_json: &str,
    now: i64,
) -> AppResult<()> {
    let changed = conn.execute(
        "UPDATE aar_loss_replacements
         SET plan_json = ?3, recovered_json = ?4, updated_at = ?5
         WHERE report_id = ?1 AND character_id = ?2",
        params![report_id, pilot, plan_json, recovered_json, now],
    )?;
    if changed != 1 {
        return Err(missing());
    }
    tracing::debug!("[AAR] saved reship plan in place");
    Ok(())
}

/// Rewrite the one reimbursement draft in place.
pub fn save_draft(
    conn: &Connection,
    pilot: i64,
    report_id: i64,
    draft_json: &str,
    now: i64,
) -> AppResult<()> {
    let changed = conn.execute(
        "UPDATE aar_loss_replacements SET draft_json = ?3, updated_at = ?4
         WHERE report_id = ?1 AND character_id = ?2",
        params![report_id, pilot, draft_json, now],
    )?;
    if changed != 1 {
        return Err(missing());
    }
    tracing::debug!("[AAR] saved reimbursement draft in place");
    Ok(())
}

/// Forget the loss bound to one report. The report itself stays.
pub fn forget(conn: &Connection, pilot: i64, report_id: i64) -> AppResult<()> {
    let changed = conn.execute(
        "DELETE FROM aar_loss_replacements WHERE report_id = ?1 AND character_id = ?2",
        params![report_id, pilot],
    )?;
    if changed != 1 {
        return Err(missing());
    }
    tracing::debug!("[AAR] forgot loss record");
    Ok(())
}

/// How many losses one pilot has on record.
pub fn count(conn: &Connection, pilot: i64) -> AppResult<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM aar_loss_replacements WHERE character_id = ?1",
        [pilot],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{db, repositories};

    const ARIA: i64 = 90000001;
    const MARCUS: i64 = 90000002;
    const FIGHT: &str = "2026.11.28 10:00:02|57|98000|30000|96";

    fn store() -> Connection {
        let conn = db::open_in_memory().unwrap();
        for pilot in [ARIA, MARCUS] {
            conn.execute("INSERT INTO characters(character_id) VALUES (?1)", [pilot])
                .unwrap();
        }
        conn
    }

    /// Every column of every stored report, as bytes.
    fn reports(conn: &Connection) -> Vec<(i64, i64, String, Vec<u8>, String, i64)> {
        let mut query = conn
            .prepare(
                "SELECT report_id, character_id, encounter_key,
                 CAST(evidence_at_generation AS BLOB), report_json, created_at
                 FROM aar_reports ORDER BY report_id",
            )
            .unwrap();
        let rows = query
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    #[test]
    fn loss_replacement_double_import_leaves_frozen_evidence_byte_for_byte() {
        let conn = store();
        let frozen = "{\"encounter\":\"x\",\"evidenceSummary\":\"frozen \\u00e9 canary\"}";
        repositories::save_aar_report_with_candidates(
            &conn,
            ARIA,
            FIGHT,
            frozen,
            "{\"summary\":\"coaching\"}",
            &[("candidate-0".into(), "{}".into())],
            1_000,
        )
        .unwrap();
        let before = reports(&conn);
        assert_eq!(before[0].3, frozen.as_bytes());

        let first = bind(&conn, ARIA, FIGHT, "REPLACED", "{\"loss\":1}", 2_000).unwrap();
        save_plan(
            &conn,
            ARIA,
            first.report_id,
            "{\"plan\":1}",
            "{\"r\":1}",
            2_100,
        )
        .unwrap();
        save_draft(&conn, ARIA, first.report_id, "{\"draft\":1}", 2_200).unwrap();
        let again = bind(&conn, ARIA, FIGHT, "REPLACED AGAIN", "{\"loss\":1}", 3_000).unwrap();

        // The stored report is untouched in every column.
        assert_eq!(reports(&conn), before);
        // One loss row, with the plan, recoveries and draft it had.
        assert_eq!(count(&conn, ARIA).unwrap(), 1);
        assert_eq!(again.report_id, first.report_id);
        assert_eq!(again.plan_json, "{\"plan\":1}");
        assert_eq!(again.recovered_json, "{\"r\":1}");
        assert_eq!(again.draft_json, "{\"draft\":1}");
        // The candidate fits of the report are still there too.
        assert_eq!(
            repositories::list_aar_candidates(&conn, first.report_id)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn loss_replacement_first_import_freezes_evidence_once() {
        let conn = store();
        let first = bind(&conn, ARIA, FIGHT, "first evidence", "{\"loss\":1}", 2_000).unwrap();
        let frozen = reports(&conn);
        assert_eq!(frozen.len(), 1);
        assert_eq!(frozen[0].3, b"first evidence");
        bind(&conn, ARIA, FIGHT, "second evidence", "{\"loss\":1}", 3_000).unwrap();
        bind(&conn, ARIA, FIGHT, "third evidence", "{\"loss\":2}", 4_000).unwrap();
        save_plan(&conn, ARIA, first.report_id, "p", "r", 5_000).unwrap();
        save_draft(&conn, ARIA, first.report_id, "d", 6_000).unwrap();
        assert_eq!(reports(&conn), frozen);
    }

    #[test]
    fn loss_replacement_another_kill_report_drops_old_recoveries_and_keeps_plan_and_draft() {
        let conn = store();
        let first = bind(&conn, ARIA, FIGHT, "e", "{\"loss\":1}", 2_000).unwrap();
        save_plan(&conn, ARIA, first.report_id, "plan", "recovered", 2_100).unwrap();
        save_draft(&conn, ARIA, first.report_id, "draft", 2_200).unwrap();
        let other = bind(&conn, ARIA, FIGHT, "e", "{\"loss\":2}", 3_000).unwrap();
        assert_eq!(other.report_id, first.report_id);
        assert_eq!(other.loss_json, "{\"loss\":2}");
        assert_eq!(other.recovered_json, "");
        assert_eq!(
            (other.plan_json.as_str(), other.draft_json.as_str()),
            ("plan", "draft")
        );
        assert_eq!(count(&conn, ARIA).unwrap(), 1);
    }

    #[test]
    fn loss_replacement_rows_are_fenced_by_pilot() {
        let conn = store();
        let mine = bind(&conn, ARIA, FIGHT, "e", "{\"loss\":1}", 2_000).unwrap();
        assert_eq!(load(&conn, MARCUS, FIGHT).unwrap(), None);
        assert!(save_plan(&conn, MARCUS, mine.report_id, "x", "x", 1).is_err());
        assert!(save_draft(&conn, MARCUS, mine.report_id, "x", 1).is_err());
        assert!(forget(&conn, MARCUS, mine.report_id).is_err());
        assert_eq!(load(&conn, ARIA, FIGHT).unwrap(), Some(mine.clone()));
        // The same fight key under another pilot is another report.
        let theirs = bind(&conn, MARCUS, FIGHT, "e", "{\"loss\":9}", 2_000).unwrap();
        assert_ne!(theirs.report_id, mine.report_id);
        assert_eq!(load(&conn, ARIA, FIGHT).unwrap(), Some(mine));
    }

    #[test]
    fn loss_replacement_rows_go_with_their_pilot_or_their_report() {
        let conn = store();
        let mine = bind(&conn, ARIA, FIGHT, "e", "{\"loss\":1}", 2_000).unwrap();
        bind(&conn, MARCUS, FIGHT, "e", "{\"loss\":9}", 2_000).unwrap();
        conn.execute("DELETE FROM characters WHERE character_id = ?1", [ARIA])
            .unwrap();
        assert_eq!(count(&conn, ARIA).unwrap(), 0);
        assert_eq!(count(&conn, MARCUS).unwrap(), 1);
        conn.execute("DELETE FROM aar_reports WHERE character_id = ?1", [MARCUS])
            .unwrap();
        assert_eq!(count(&conn, MARCUS).unwrap(), 0);
        // Forgetting a loss leaves its report in place.
        conn.execute("INSERT INTO characters(character_id) VALUES (?1)", [ARIA])
            .unwrap();
        let again = bind(&conn, ARIA, FIGHT, "e2", "{\"loss\":1}", 2_000).unwrap();
        assert_eq!(again.report_id, mine.report_id);
        let before = reports(&conn);
        forget(&conn, ARIA, again.report_id).unwrap();
        assert_eq!(reports(&conn), before);
        assert_eq!(load(&conn, ARIA, FIGHT).unwrap(), None);
    }

    #[test]
    fn loss_replacement_list_and_open_reach_a_loss_without_its_fight_key() {
        let conn = store();
        let first = bind(&conn, ARIA, FIGHT, "e", "{\"loss\":1}", 2_000).unwrap();
        let second = bind(&conn, ARIA, "another fight", "e", "{\"loss\":2}", 3_000).unwrap();
        let other = bind(&conn, MARCUS, FIGHT, "e", "{\"loss\":9}", 4_000).unwrap();
        // Newest first, and only the pilot's own.
        assert_eq!(
            list(&conn, ARIA).unwrap(),
            [
                (second.report_id, "{\"loss\":2}".to_string()),
                (first.report_id, "{\"loss\":1}".to_string())
            ]
        );
        assert_eq!(list(&conn, MARCUS).unwrap().len(), 1);
        // Opened by report, it is the row the fight key finds.
        let opened = open(&conn, ARIA, first.report_id).unwrap().unwrap();
        assert_eq!(Some(&opened), load(&conn, ARIA, FIGHT).unwrap().as_ref());
        assert_eq!(opened.encounter_key, FIGHT);
        assert_eq!(open(&conn, MARCUS, first.report_id).unwrap(), None);
        assert_eq!(open(&conn, ARIA, other.report_id).unwrap(), None);
        // A loss worked on last comes first.
        save_draft(&conn, ARIA, first.report_id, "{}", 5_000).unwrap();
        assert_eq!(list(&conn, ARIA).unwrap()[0].0, first.report_id);
    }

    #[test]
    fn loss_replacement_hold_ownership_is_one_row_and_goes_with_its_plan() {
        use std::collections::BTreeMap;
        let conn = store();
        let a = bind(&conn, ARIA, FIGHT, "e", "{\"loss\":1}", 2_000)
            .unwrap()
            .report_id;
        let b = bind(&conn, ARIA, "another fight", "e", "{\"loss\":2}", 2_000)
            .unwrap()
            .report_id;
        let plan = |number: i64| StationPlan {
            pilot: ARIA,
            number,
            destination: 60003760,
            copies: 1,
            hull: 587,
            per_copy: BTreeMap::from([(2889, 4)]),
            protected: BTreeMap::new(),
        };
        let listed = |plan: &StationPlan| Reservation {
            plan: plan.clone(),
            claims: Default::default(),
        };
        let saved = |plan: &'static str| Saved {
            plan,
            recovered: "{}",
            now: 3_000,
        };
        let links = |conn: &Connection| -> i64 {
            conn.query_row("SELECT COUNT(*) FROM aar_loss_holds", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(hold_number(&conn, ARIA, a).unwrap(), 1);
        demo_hold(&conn, ARIA, a, &plan(1), saved("{\"p\":1}")).unwrap();
        assert_eq!(held(&conn, ARIA, a).unwrap(), Some(1));
        let stored = load(&conn, ARIA, FIGHT).unwrap().unwrap();
        assert_eq!(
            (stored.held, stored.plan_json.as_str()),
            (Some(1), "{\"p\":1}")
        );
        // Another loss cannot take the number A owns, and nothing of
        // the attempt is kept: no link, and its plan as it was.
        assert!(demo_hold(&conn, ARIA, b, &plan(1), saved("{\"p\":2}")).is_err());
        assert_eq!(held(&conn, ARIA, b).unwrap(), None);
        assert_ne!(
            open(&conn, ARIA, b).unwrap().unwrap().plan_json,
            "{\"p\":2}"
        );
        // Nor can another pilot hold for A's loss, or read its hold.
        assert!(demo_hold(&conn, MARCUS, a, &plan(1), saved("{}")).is_err());
        assert_eq!(held(&conn, MARCUS, a).unwrap(), None);
        assert_eq!(demo_release(&conn, MARCUS, a).unwrap(), None);
        assert_eq!(
            (
                hold_number(&conn, ARIA, a).unwrap(),
                hold_number(&conn, ARIA, b).unwrap()
            ),
            (1, 2)
        );
        // A holds again for a changed plan: the same number, one link.
        let mut wider = plan(1);
        wider.per_copy.insert(2048, 1);
        demo_hold(&conn, ARIA, a, &wider, saved("{\"p\":3}")).unwrap();
        assert_eq!((links(&conn), held(&conn, ARIA, a).unwrap()), (1, Some(1)));
        // The reservations still carry that plan: the link stays.
        demo_sync(&conn, &[listed(&wider)]).unwrap();
        assert_eq!(held(&conn, ARIA, a).unwrap(), Some(1));
        // The number now names another plan: it is not A's any more, and
        // B cannot take a number that is in use either.
        demo_sync(&conn, &[listed(&plan(1))]).unwrap();
        assert_eq!((links(&conn), held(&conn, ARIA, a).unwrap()), (0, None));
        assert_eq!(demo_release(&conn, ARIA, a).unwrap(), None);
        assert!(demo_hold(&conn, ARIA, b, &plan(1), saved("{}")).is_err());
        assert_eq!(hold_number(&conn, ARIA, b).unwrap(), 2);
        // Released everywhere, the number is free and B takes it.
        demo_sync(&conn, &[]).unwrap();
        assert_eq!(hold_number(&conn, ARIA, b).unwrap(), 1);
        demo_hold(&conn, ARIA, b, &plan(1), saved("{}")).unwrap();
        assert_eq!(held(&conn, ARIA, b).unwrap(), Some(1));
        // A owns nothing and releases nothing. B releases its own.
        assert_eq!(demo_release(&conn, ARIA, a).unwrap(), None);
        assert_eq!(held(&conn, ARIA, b).unwrap(), Some(1));
        assert_eq!(demo_release(&conn, ARIA, b).unwrap(), Some(1));
        assert_eq!(links(&conn), 0);
        assert_eq!(demo_release(&conn, ARIA, b).unwrap(), None);
        // A link goes with its loss, and with its pilot.
        demo_hold(&conn, ARIA, b, &plan(1), saved("{}")).unwrap();
        forget(&conn, ARIA, b).unwrap();
        assert_eq!(links(&conn), 0);
        demo_sync(&conn, &[]).unwrap();
        demo_hold(&conn, ARIA, a, &plan(1), saved("{}")).unwrap();
        conn.execute("DELETE FROM characters WHERE character_id = ?1", [ARIA])
            .unwrap();
        assert_eq!(links(&conn), 0);
    }

    #[test]
    fn loss_replacement_table_is_added_to_a_database_that_predates_it() {
        let conn = store();
        conn.execute_batch("DROP TABLE aar_loss_holds; DROP TABLE aar_loss_replacements;")
            .unwrap();
        conn.execute_batch(db::SCHEMA_SQL).unwrap();
        let bound = bind(&conn, ARIA, FIGHT, "e", "{\"loss\":1}", 2_000).unwrap();
        assert_eq!(count(&conn, ARIA).unwrap(), 1);
        assert_eq!(held(&conn, ARIA, bound.report_id).unwrap(), None);
    }
}
