use super::*;
use crate::pantry::{read_snapshot, readiness::StationPlan};
use crate::storage::{
    coverage::{Record, Source, Status},
    db,
    repositories::{self as repo, station_reservations},
};

const SCOPES: &str =
    "esi-skills.read_skills.v1 esi-skills.read_skillqueue.v1 esi-assets.read_assets.v1";

fn grant(conn: &Connection, pilot: i64, scopes: &str) {
    repo::set_token_meta(
        conn,
        &repo::TokenMetaRow {
            character_id: pilot,
            scopes: scopes.into(),
            ..Default::default()
        },
    )
    .unwrap();
}

fn seed(conn: &Connection) {
    conn.execute_batch("INSERT INTO characters(character_id) VALUES (1),(2),(3)")
        .unwrap();
    grant(conn, 1, "publicData");
    grant(conn, 2, SCOPES);
    grant(conn, 3, SCOPES);
    repo::replace_character_assets(
        conn,
        2,
        &[repo::CharacterAssetRow {
            character_id: 2,
            item_id: 101,
            type_id: 587,
            location_id: 10,
            location_flag: "Hangar".into(),
            location_type: "station".into(),
            quantity: 2,
            ..Default::default()
        }],
    )
    .unwrap();
}

fn draft() -> StationDraft {
    StationDraft {
        plan: StationPlan {
            pilot: 2,
            number: 1,
            destination: 10,
            copies: 1,
            hull: 587,
            per_copy: [(587, 1)].into(),
            ..Default::default()
        },
        owners: [2].into(),
        ..Default::default()
    }
}

fn names() -> NameResolver {
    let mut names = NameResolver::new();
    names.insert_with_category(10, "North".into(), "station".into());
    names.insert_with_category(587, "Rifter".into(), "inventory_type".into());
    names
}

fn reserve(conn: &Connection) -> AppResult<i64> {
    save(
        conn,
        1,
        &[2, 3].into(),
        "yesterday",
        Some(Reserve {
            draft: &draft(),
            snapshot: &read_snapshot(conn, &[(2, "Pilot".into())])?,
            expected: &station_reservations(conn)?,
            names: &names(),
        }),
    )
}

#[test]
fn session_next_step_save_requires_linked_owner_authorized_pilots_and_bounded_payload() {
    let conn = db::open_in_memory().unwrap();
    seed(&conn);
    assert!(save(&conn, 1, &[1].into(), "ungranted", None).is_err());
    assert!(save(&conn, 1, &[2].into(), &"x".repeat(256 * 1024 + 1), None).is_err());
    assert!(save(&conn, 1, &[2].into(), " ", None).is_err());
    repo::delete_token_meta(&conn, 1).unwrap();
    assert!(reserve(&conn).is_err());
    assert!(station_reservations(&conn).unwrap().is_empty());
    grant(&conn, 1, "publicData");
    assert!(list(&conn, 1).unwrap().is_empty());
}

#[test]
fn session_next_step_reopen_after_movement_and_delete_only_as_owner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.db");
    let conn = db::open_db(&path).unwrap();
    seed(&conn);
    let id = reserve(&conn).unwrap();
    assert_eq!(station_reservations(&conn).unwrap()[0].claims.len(), 1);
    repo::replace_character_assets(&conn, 2, &[]).unwrap();
    drop(conn);
    let conn = db::open_db(&path).unwrap();
    assert!(list(&conn, 2).unwrap().is_empty());
    assert!(delete(&conn, 2, id).is_err());
    let saved = list(&conn, 1).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].pilots, BTreeSet::from([2, 3]));
    assert_eq!(saved[0].payload, "yesterday");
    assert_eq!(saved[0].claim, Some((2, 1)));
    delete(&conn, 1, id).unwrap();
    assert!(station_reservations(&conn).unwrap().is_empty());
    assert!(list(&conn, 1).unwrap().is_empty());
}

#[test]
fn session_next_step_failed_save_rolls_back_and_existing_plans_cannot_be_rebound() {
    let conn = db::open_in_memory().unwrap();
    seed(&conn);
    conn.execute_batch(
        "CREATE TEMP TRIGGER interrupt_goal BEFORE INSERT ON session_pilots
         BEGIN SELECT RAISE(ABORT, 'interrupted'); END;",
    )
    .unwrap();
    assert!(reserve(&conn).is_err());
    assert!(station_reservations(&conn).unwrap().is_empty());
    conn.execute_batch("DROP TRIGGER interrupt_goal").unwrap();
    let id = reserve(&conn).unwrap();
    assert!(reserve(&conn).is_err());
    let mut edited = draft();
    edited.plan.copies = 2;
    let ledger = repo::reserve_station_plan(
        &conn,
        &edited,
        &read_snapshot(&conn, &[(2, "Pilot".into())]).unwrap(),
        &station_reservations(&conn).unwrap(),
        &names(),
        false,
    )
    .unwrap();
    let saved = list(&conn, 1).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].claim, None);
    delete(&conn, 1, id).unwrap();
    assert_eq!(station_reservations(&conn).unwrap(), ledger);
}

#[test]
fn session_next_step_character_token_and_grant_loss_remove_whole_goal() {
    for pilot in [1, 2, 3] {
        for token_only in [true, false] {
            let conn = db::open_in_memory().unwrap();
            seed(&conn);
            reserve(&conn).unwrap();
            if token_only {
                repo::delete_token_meta(&conn, pilot).unwrap();
            } else {
                repo::delete_character(&conn, pilot).unwrap();
                conn.execute("INSERT INTO characters(character_id) VALUES (?)", [pilot])
                    .unwrap();
            }
            grant(&conn, pilot, SCOPES);
            assert!(list(&conn, 1).unwrap().is_empty());
            assert!(station_reservations(&conn).unwrap().is_empty());
        }
    }
    for lost in SCOPES.split_whitespace() {
        let conn = db::open_in_memory().unwrap();
        seed(&conn);
        reserve(&conn).unwrap();
        save(&conn, 3, &[2].into(), "independent", None).unwrap();
        grant(&conn, 3, &SCOPES.replace(lost, ""));
        assert!(reserve(&conn).is_err());
        grant(&conn, 3, SCOPES);
        assert!(list(&conn, 1).unwrap().is_empty());
        assert!(station_reservations(&conn).unwrap().is_empty());
        assert_eq!(list(&conn, 3).unwrap().len(), 1);
    }
}

#[test]
fn session_next_step_denial_purges_selected_pilot_but_offline_does_not() {
    for source in [Source::Assets, Source::Skills] {
        let conn = db::open_in_memory().unwrap();
        seed(&conn);
        reserve(&conn).unwrap();
        let record = |status| Record {
            owner: 3,
            source,
            status,
            requested_at: 100,
            completed_at: 101,
            observed_at: None,
            expires_at: None,
            retry_at: None,
            etag: None,
            pages: 0,
            expected: None,
            count: 0,
        };
        coverage::save(&conn, &record(Status::Offline), None).unwrap();
        assert_eq!(list(&conn, 1).unwrap().len(), 1);
        coverage::save(&conn, &record(Status::Revoked), None).unwrap();
        assert!(reserve(&conn).is_err());
        assert!(station_reservations(&conn).unwrap().is_empty());
        coverage::save(&conn, &record(Status::Offline), None).unwrap();
        assert!(list(&conn, 1).unwrap().is_empty());
    }
}

#[test]
fn session_next_step_explicit_refusal_joins_caller_transaction_and_spares_unrelated_goals() {
    let conn = db::open_in_memory().unwrap();
    seed(&conn);
    reserve(&conn).unwrap();
    save(&conn, 3, &[2].into(), "owned", None).unwrap();
    save(&conn, 2, &[2].into(), "independent", None).unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    forget(&tx, 3).unwrap();
    assert!(list(&tx, 1).unwrap().is_empty());
    assert!(list(&tx, 3).unwrap().is_empty());
    assert!(station_reservations(&tx).unwrap().is_empty());
    tx.rollback().unwrap();
    assert_eq!(list(&conn, 1).unwrap().len(), 1);
    assert_eq!(station_reservations(&conn).unwrap().len(), 1);
    forget(&conn, 3).unwrap();
    assert_eq!(list(&conn, 2).unwrap().len(), 1);
}
