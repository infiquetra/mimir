//! Activity returns storage (#701): a pilot's runs, the lines of each run,
//! and the public loyalty store offers cache. Every SQLite query for this
//! card lives here. Runs and lines cascade from `characters`; a line cascades
//! from its run. An observed event is unique per pilot in `activity_lines`,
//! so a second attempt to count it changes nothing.

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::app::activity_returns::{Activity, EventKey, Kind, Ledger, Line, Run, Source};
use crate::error::AppResult;
use crate::esi::endpoints::LoyaltyStore;
use crate::esi::models::parse_loyalty_offers;
use crate::mining::ledger::CyclePart;

/// Every run and line. Rows whose stored keys no longer parse are left out
/// rather than guessed, and so are lines of a run that was left out.
pub fn load(conn: &Connection) -> AppResult<Ledger> {
    let mut ledger = Ledger::default();
    let mut runs = conn.prepare(
        "SELECT run_id, character_id, activity, started_at, ended_at, prep_secs, travel_secs, note
         FROM activity_runs ORDER BY started_at, run_id",
    )?;
    let rows = runs.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<i64>>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, i64>(6)?,
            r.get::<_, String>(7)?,
        ))
    })?;
    for row in rows {
        let (id, pilot, activity, started_at, ended_at, prep_secs, travel_secs, note) = row?;
        let Some(activity) = Activity::parse(&activity) else {
            tracing::warn!("[DB] activity run with an unknown activity left out");
            continue;
        };
        ledger.runs.push(Run {
            id,
            pilot,
            activity,
            started_at,
            ended_at,
            prep_secs,
            travel_secs,
            note,
        });
    }
    let mut lines = conn.prepare(
        "SELECT line_id, run_id, character_id, kind, part, source, event_id, at, cents,
                type_id, name, units, estimate, estimated_at
         FROM activity_lines ORDER BY line_id",
    )?;
    let rows = lines.query_map([], |r| {
        Ok((
            (
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<i64>>(6)?,
            ),
            (
                r.get::<_, i64>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, Option<i64>>(12)?,
                r.get::<_, Option<i64>>(13)?,
            ),
        ))
    })?;
    let mut skipped = 0usize;
    for row in rows {
        let ((id, run, pilot, kind, part, source, event_id), rest) = row?;
        let (at, cents, type_id, name, units, estimate, estimated_at) = rest;
        let kind = Kind::parse(&kind);
        let part = part.as_deref().map(CyclePart::parse);
        let event = match (source.as_deref().map(Source::parse), event_id) {
            (None, None) => Some(None),
            (Some(Some(source)), Some(id)) => Some(Some(EventKey { source, id })),
            _ => None,
        };
        let belongs = ledger.run(run).is_some_and(|r| r.pilot == pilot);
        let (Some(kind), Some(event), Some(part), true) = (
            kind,
            event,
            match part {
                None => Some(None),
                Some(Some(p)) => Some(Some(p)),
                Some(None) => None,
            },
            belongs,
        ) else {
            skipped += 1;
            continue;
        };
        ledger.lines.push(Line {
            id,
            run,
            pilot,
            kind,
            part,
            event,
            at,
            cents,
            type_id,
            name,
            units,
            estimate,
            estimated_at,
        });
    }
    if skipped > 0 {
        tracing::warn!(skipped, "[DB] activity lines that no longer parse left out");
    }
    tracing::debug!(
        runs = ledger.runs.len(),
        lines = ledger.lines.len(),
        "[DB] activity runs loaded"
    );
    Ok(ledger)
}

/// Insert a run (id 0) and return its new id, or update an existing run of
/// the same pilot. `None` when the run to update is gone or belongs to
/// another pilot.
pub fn save_run(conn: &Connection, run: &Run) -> AppResult<Option<i64>> {
    if run.id == 0 {
        conn.execute(
            "INSERT INTO activity_runs
                 (character_id, activity, started_at, ended_at, prep_secs, travel_secs, note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                run.pilot,
                run.activity.key(),
                run.started_at,
                run.ended_at,
                run.prep_secs,
                run.travel_secs,
                run.note
            ],
        )?;
        return Ok(Some(conn.last_insert_rowid()));
    }
    let changed = conn.execute(
        "UPDATE activity_runs
         SET activity = ?3, started_at = ?4, ended_at = ?5, prep_secs = ?6,
             travel_secs = ?7, note = ?8
         WHERE run_id = ?1 AND character_id = ?2",
        params![
            run.id,
            run.pilot,
            run.activity.key(),
            run.started_at,
            run.ended_at,
            run.prep_secs,
            run.travel_secs,
            run.note
        ],
    )?;
    Ok((changed == 1).then_some(run.id))
}

/// Delete a run and, through the cascade, every line of it.
pub fn delete_run(conn: &Connection, run: i64) -> AppResult<bool> {
    Ok(conn.execute("DELETE FROM activity_runs WHERE run_id = ?1", [run])? == 1)
}

/// Store lines in one transaction. An observed event already counted for
/// that pilot is skipped. Returns how many lines were stored.
pub fn add_lines(conn: &Connection, lines: &[Line]) -> AppResult<usize> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut stored = 0;
    {
        let mut insert = tx.prepare(
            "INSERT INTO activity_lines
                 (run_id, character_id, kind, part, source, event_id, at, cents, type_id,
                  name, units, estimate, estimated_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13
             WHERE EXISTS (SELECT 1 FROM activity_runs WHERE run_id = ?1 AND character_id = ?2)
             ON CONFLICT (character_id, source, event_id) DO NOTHING",
        )?;
        for line in lines {
            stored += insert.execute(params![
                line.run,
                line.pilot,
                line.kind.key(),
                line.part.map(CyclePart::key),
                line.event.map(|e| e.source.key()),
                line.event.map(|e| e.id),
                line.at,
                line.cents,
                line.type_id,
                line.name,
                line.units,
                line.estimate,
                line.estimated_at
            ])?;
        }
    }
    tx.commit()?;
    tracing::debug!(stored, offered = lines.len(), "[DB] activity lines stored");
    Ok(stored)
}

pub fn remove_line(conn: &Connection, line: i64) -> AppResult<bool> {
    Ok(conn.execute("DELETE FROM activity_lines WHERE line_id = ?1", [line])? == 1)
}

/// The stored copy of one store's offers, checked again on the way out.
pub fn load_store(conn: &Connection, corporation_id: i64) -> AppResult<Option<LoyaltyStore>> {
    let Some((fetched_at, expires_at, rejected)) = conn
        .query_row(
            "SELECT fetched_at, expires_at, rejected FROM loyalty_store_fetches
             WHERE corporation_id = ?1",
            [corporation_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut query = conn.prepare(
        "SELECT offer_id, type_id, quantity, lp_cost, isk_cost, ak_cost, required_items
         FROM loyalty_store_offers WHERE corporation_id = ?1 ORDER BY offer_id",
    )?;
    let rows = query.query_map([corporation_id], |r| {
        let items: String = r.get(6)?;
        Ok(serde_json::json!({
            "offer_id": r.get::<_, i64>(0)?,
            "type_id": r.get::<_, i64>(1)?,
            "quantity": r.get::<_, i64>(2)?,
            "lp_cost": r.get::<_, i64>(3)?,
            "isk_cost": r.get::<_, i64>(4)?,
            "ak_cost": r.get::<_, i64>(5)?,
            "required_items": serde_json::from_str::<serde_json::Value>(&items)
                .unwrap_or(serde_json::Value::Null),
        }))
    })?;
    let values = rows.collect::<Result<Vec<_>, _>>()?;
    let parsed = parse_loyalty_offers(&serde_json::Value::Array(values)).unwrap_or_default();
    Ok(Some(LoyaltyStore {
        corporation_id,
        offers: parsed.offers,
        rejected: usize::try_from(rejected).unwrap_or(0) + parsed.rejected,
        fetched_at,
        expires_at,
    }))
}

/// Replace one store's stored offers with a fresh copy.
pub fn save_store(conn: &Connection, store: &LoyaltyStore) -> AppResult<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM loyalty_store_offers WHERE corporation_id = ?1",
        [store.corporation_id],
    )?;
    {
        let mut insert = tx.prepare(
            "INSERT INTO loyalty_store_offers
                 (corporation_id, offer_id, type_id, quantity, lp_cost, isk_cost, ak_cost,
                  required_items)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for offer in &store.offers {
            insert.execute(params![
                store.corporation_id,
                offer.offer_id,
                offer.type_id,
                offer.quantity,
                offer.lp_cost,
                offer.isk_cost,
                offer.ak_cost,
                serde_json::to_string(&offer.required_items)?,
            ])?;
        }
    }
    tx.execute(
        "INSERT INTO loyalty_store_fetches (corporation_id, fetched_at, expires_at, rejected)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (corporation_id) DO UPDATE SET
             fetched_at = excluded.fetched_at, expires_at = excluded.expires_at,
             rejected = excluded.rejected",
        params![
            store.corporation_id,
            store.fetched_at,
            store.expires_at,
            i64::try_from(store.rejected).unwrap_or(i64::MAX)
        ],
    )?;
    tx.commit()?;
    tracing::debug!(
        offers = store.offers.len(),
        "[DB] loyalty store offers stored"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::activity_returns::{assign, Observed};
    use crate::esi::models::{LoyaltyOffer, LoyaltyRequiredItem};
    use crate::storage::{db, repositories};

    const ARIA: i64 = 90_000_001;
    const MARCUS: i64 = 90_000_002;
    const T0: i64 = 1_795_860_000;

    fn pilot(conn: &Connection, id: i64) {
        repositories::upsert_character(
            conn,
            &repositories::CharacterRow {
                character_id: id,
                name: "Pilot".into(),
                corporation_id: 1,
                alliance_id: None,
                is_active: false,
            },
        )
        .unwrap();
    }

    fn run(pilot: i64) -> Run {
        Run {
            id: 0,
            pilot,
            activity: Activity::Abyssal,
            started_at: T0,
            ended_at: Some(T0 + 1_800),
            prep_secs: 300,
            travel_secs: 0,
            note: "T3 dark".into(),
        }
    }

    fn bounty(pilot: i64, id: i64) -> Observed {
        Observed {
            pilot,
            key: EventKey {
                source: Source::Journal,
                id,
            },
            at: T0 + 600,
            kind: Kind::Income,
            part: None,
            cents: 12_000,
            type_id: 0,
            name: String::new(),
            units: 0,
            estimate: None,
            estimated_at: None,
            what: "Bounty",
        }
    }

    #[test]
    fn activity_returns_runs_and_lines_round_trip_and_count_an_event_once() {
        let conn = db::open_in_memory().unwrap();
        pilot(&conn, ARIA);
        pilot(&conn, MARCUS);
        let first = save_run(&conn, &run(ARIA)).unwrap().unwrap();
        let second = save_run(&conn, &run(ARIA)).unwrap().unwrap();
        let ledger = load(&conn).unwrap();
        assert_eq!(ledger.runs.len(), 2);
        assert_eq!(ledger.runs[0].note, "T3 dark");

        let line = assign(&ledger, &bounty(ARIA, 7), first, T0 + 3_600).unwrap();
        assert_eq!(add_lines(&conn, std::slice::from_ref(&line)).unwrap(), 1);
        // The same event offered to another run, or again, is not stored.
        let again = Line {
            run: second,
            ..line.clone()
        };
        assert_eq!(add_lines(&conn, &[again, line.clone()]).unwrap(), 0);
        // A line naming a run of another pilot is not stored either.
        let stray = Line {
            pilot: MARCUS,
            ..line.clone()
        };
        assert_eq!(add_lines(&conn, &[stray]).unwrap(), 0);
        // Manual lines carry no event and never collide.
        let manual = Line {
            event: None,
            ..line.clone()
        };
        assert_eq!(add_lines(&conn, &[manual.clone(), manual]).unwrap(), 2);
        let ledger = load(&conn).unwrap();
        assert_eq!(ledger.lines.len(), 3);
        assert_eq!(ledger.lines[0].event, line.event);
        assert_eq!(ledger.taken(ARIA, line.event.unwrap()), Some(first));

        // An edit keeps the pilot; an edit naming another pilot changes nothing.
        let edited = Run {
            id: first,
            ended_at: Some(T0 + 3_000),
            ..run(ARIA)
        };
        assert_eq!(save_run(&conn, &edited).unwrap(), Some(first));
        let hijack = Run {
            id: first,
            ..run(MARCUS)
        };
        assert_eq!(save_run(&conn, &hijack).unwrap(), None);
        assert_eq!(
            load(&conn).unwrap().run(first).unwrap().ended_at,
            Some(T0 + 3_000)
        );

        // Deleting a run takes its lines with it.
        assert!(delete_run(&conn, first).unwrap());
        let ledger = load(&conn).unwrap();
        assert_eq!((ledger.runs.len(), ledger.lines.len()), (1, 0));
        let line = ledger.lines.first().map(|l| l.id).unwrap_or(0);
        assert!(!remove_line(&conn, line).unwrap());
    }

    #[test]
    fn activity_returns_removing_a_pilot_cascades_runs_and_lines() {
        let conn = db::open_in_memory().unwrap();
        pilot(&conn, ARIA);
        pilot(&conn, MARCUS);
        let aria = save_run(&conn, &run(ARIA)).unwrap().unwrap();
        let marcus = save_run(&conn, &run(MARCUS)).unwrap().unwrap();
        let ledger = load(&conn).unwrap();
        let lines = [
            assign(&ledger, &bounty(ARIA, 1), aria, T0 + 3_600).unwrap(),
            assign(&ledger, &bounty(MARCUS, 1), marcus, T0 + 3_600).unwrap(),
        ];
        assert_eq!(add_lines(&conn, &lines).unwrap(), 2, "same id, two pilots");
        repositories::delete_character(&conn, ARIA).unwrap();
        let ledger = load(&conn).unwrap();
        assert!(ledger.runs.iter().all(|r| r.pilot == MARCUS));
        assert!(ledger.lines.iter().all(|l| l.pilot == MARCUS));
        assert_eq!(ledger.lines.len(), 1);
    }

    #[test]
    fn activity_returns_rows_that_no_longer_parse_are_left_out() {
        let conn = db::open_in_memory().unwrap();
        pilot(&conn, ARIA);
        let id = save_run(&conn, &run(ARIA)).unwrap().unwrap();
        conn.execute(
            "INSERT INTO activity_lines (run_id, character_id, kind, at) VALUES (?1, ?2, 'gift', 1)",
            params![id, ARIA],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO activity_runs (character_id, activity, started_at) VALUES (?1, 'piracy', 5)",
            [ARIA],
        )
        .unwrap();
        let ledger = load(&conn).unwrap();
        assert_eq!(ledger.runs.len(), 1);
        assert!(ledger.lines.is_empty());
    }

    #[test]
    fn activity_returns_loyalty_store_cache_round_trips_and_is_checked_again() {
        let conn = db::open_in_memory().unwrap();
        assert_eq!(load_store(&conn, 1_000_166).unwrap(), None);
        let store = LoyaltyStore {
            corporation_id: 1_000_166,
            offers: vec![LoyaltyOffer {
                offer_id: 101,
                type_id: 636,
                quantity: 5_000,
                lp_cost: 1_000,
                isk_cost: 200_000,
                ak_cost: 0,
                required_items: vec![LoyaltyRequiredItem {
                    type_id: 34,
                    quantity: 1_000,
                }],
            }],
            rejected: 2,
            fetched_at: T0,
            expires_at: T0 + 60,
        };
        save_store(&conn, &store).unwrap();
        assert_eq!(load_store(&conn, 1_000_166).unwrap(), Some(store.clone()));
        // A fresh copy replaces the old one completely.
        let fresh = LoyaltyStore {
            offers: Vec::new(),
            rejected: 0,
            fetched_at: T0 + 100,
            expires_at: T0 + 200,
            ..store.clone()
        };
        save_store(&conn, &fresh).unwrap();
        assert_eq!(load_store(&conn, 1_000_166).unwrap(), Some(fresh));
        // A tampered row is refused when read back, never trusted.
        save_store(&conn, &store).unwrap();
        conn.execute(
            "UPDATE loyalty_store_offers SET required_items = 'oops'",
            [],
        )
        .unwrap();
        let read = load_store(&conn, 1_000_166).unwrap().unwrap();
        assert!(read.offers.is_empty());
        assert_eq!(read.rejected, 3);
        // A copy stored with a repeated trade-in item replays combined.
        let mut repeated = store.clone();
        repeated.offers[0].required_items = vec![
            LoyaltyRequiredItem {
                type_id: 34,
                quantity: 600,
            },
            LoyaltyRequiredItem {
                type_id: 34,
                quantity: 400,
            },
        ];
        save_store(&conn, &repeated).unwrap();
        assert_eq!(load_store(&conn, 1_000_166).unwrap(), Some(store));
    }
}
