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

use crate::error::{AppError, AppResult};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

/// One stored loss. The four payloads are JSON owned by the app layer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stored {
    pub report_id: i64,
    pub loss_json: String,
    pub plan_json: String,
    pub recovered_json: String,
    pub draft_json: String,
}

fn missing() -> AppError {
    AppError::Message("Loss record unavailable for this pilot".into())
}

fn read(conn: &Connection, pilot: i64, encounter_key: &str) -> AppResult<Option<Stored>> {
    Ok(conn
        .query_row(
            "SELECT l.report_id, l.loss_json, l.plan_json, l.recovered_json, l.draft_json
             FROM aar_loss_replacements l JOIN aar_reports r USING(report_id)
             WHERE l.character_id = ?1 AND r.character_id = ?1 AND r.encounter_key = ?2",
            params![pilot, encounter_key],
            |row| {
                Ok(Stored {
                    report_id: row.get(0)?,
                    loss_json: row.get(1)?,
                    plan_json: row.get(2)?,
                    recovered_json: row.get(3)?,
                    draft_json: row.get(4)?,
                })
            },
        )
        .optional()?)
}

/// The loss stored for one pilot's fight, if any.
pub fn load(conn: &Connection, pilot: i64, encounter_key: &str) -> AppResult<Option<Stored>> {
    tracing::debug!("[AAR] loading loss record");
    read(conn, pilot, encounter_key)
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
    fn loss_replacement_table_is_added_to_a_database_that_predates_it() {
        let conn = store();
        conn.execute_batch("DROP TABLE aar_loss_replacements;")
            .unwrap();
        conn.execute_batch(db::SCHEMA_SQL).unwrap();
        bind(&conn, ARIA, FIGHT, "e", "{\"loss\":1}", 2_000).unwrap();
        assert_eq!(count(&conn, ARIA).unwrap(), 1);
    }
}
