use super::*;
use crate::storage::db;

const TIME: i64 = 1_800_000_000;
const ASSETS: &str = r#"[{"item_id":12,"type_id":34,"quantity":3,"location_flag":"Cargo"}]"#;
const SKILLS: &str = r#"{"skills":[{"skill_id":56,"active_skill_level":3}],"total_sp":8000}"#;

fn seed_characters(db: &Connection) {
    db.execute_batch("INSERT INTO characters (character_id) VALUES (1), (2), (3)")
        .unwrap();
}

fn complete(owner: i64, source: Source) -> Record {
    Record {
        owner,
        source,
        status: Status::Complete,
        requested_at: TIME,
        completed_at: TIME + 1,
        observed_at: Some(TIME + 1),
        expires_at: Some(TIME + 60),
        retry_at: None,
        etag: Some("first-observation".to_owned()),
        pages: 1,
        expected: Some(1),
        count: 1,
    }
}

#[test]
fn decision_coverage_restart_keeps_last_complete_snapshot_after_failed_final_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("coverage.db");
    let conn = db::open_db(&path).unwrap();
    seed_characters(&conn);
    let original = complete(1, Source::Assets);
    save(&conn, &original, Some(ASSETS)).unwrap();
    let failed = Record {
        status: Status::Partial,
        requested_at: TIME + 60,
        completed_at: TIME + 64,
        observed_at: Some(TIME + 63),
        expires_at: Some(TIME + 300),
        retry_at: Some(TIME + 180),
        etag: Some("failed-page".to_owned()),
        pages: 2,
        expected: Some(3),
        count: 2,
        ..original.clone()
    };
    save(&conn, &failed, Some("[]")).unwrap();
    drop(conn);

    let conn = db::open_db(&path).unwrap();
    assert_eq!(
        list(&conn, 1).unwrap(),
        vec![Record {
            observed_at: original.observed_at,
            expires_at: original.expires_at,
            etag: original.etag.clone(),
            count: original.count,
            ..failed
        }]
    );
    assert_eq!(
        payload(&conn, 1, Source::Assets).unwrap().as_deref(),
        Some(ASSETS)
    );
    assert_eq!(
        repositories::list_character_assets(&conn, 1).unwrap()[0].quantity,
        3
    );

    let genuinely_empty = Record {
        status: Status::GenuineEmpty,
        requested_at: TIME + 181,
        completed_at: TIME + 182,
        observed_at: Some(TIME + 182),
        expires_at: Some(TIME + 240),
        etag: None,
        count: 0,
        ..original
    };
    save(&conn, &genuinely_empty, Some("[]")).unwrap();
    assert_eq!(list(&conn, 1).unwrap(), vec![genuinely_empty]);
    assert_eq!(
        payload(&conn, 1, Source::Assets).unwrap().as_deref(),
        Some("[]")
    );
    assert!(repositories::list_character_assets(&conn, 1)
        .unwrap()
        .is_empty());
}

#[test]
fn decision_coverage_permission_loss_purges_only_affected_sources_and_owners() {
    let conn = db::open_in_memory().unwrap();
    seed_characters(&conn);
    save(&conn, &complete(1, Source::Assets), Some(ASSETS)).unwrap();
    save(&conn, &complete(1, Source::Skills), Some(SKILLS)).unwrap();
    save(&conn, &complete(2, Source::Assets), Some(ASSETS)).unwrap();
    conn.execute(
        "INSERT INTO skill_queue (character_id, queue_position, skill_id) VALUES (1, 0, 56)",
        [],
    )
    .unwrap();

    save(
        &conn,
        &Record {
            status: Status::Revoked,
            ..complete(1, Source::Assets)
        },
        Some(ASSETS),
    )
    .unwrap();
    assert!(payload(&conn, 1, Source::Assets).unwrap().is_none());
    assert!(repositories::list_character_assets(&conn, 1)
        .unwrap()
        .is_empty());
    let rows = list(&conn, 1).unwrap();
    assert_eq!(rows[0].status, Status::Revoked);
    assert_eq!(rows[0].observed_at, None);
    assert_eq!(rows[0].expires_at, None);
    assert_eq!(rows[0].etag, None);
    assert_eq!(rows[0].count, 0);
    assert_eq!(rows[1], complete(1, Source::Skills));
    assert_eq!(
        repositories::list_character_skills(&conn, 1).unwrap().len(),
        1
    );

    save(
        &conn,
        &Record {
            status: Status::MissingScope,
            ..complete(1, Source::Skills)
        },
        None,
    )
    .unwrap();
    assert!(payload(&conn, 1, Source::Skills).unwrap().is_none());
    assert!(repositories::list_character_skills(&conn, 1)
        .unwrap()
        .is_empty());
    assert!(repositories::list_skill_queue(&conn, 1).unwrap().is_empty());
    assert_eq!(list(&conn, 2).unwrap(), vec![complete(2, Source::Assets)]);
    assert_eq!(
        payload(&conn, 2, Source::Assets).unwrap().as_deref(),
        Some(ASSETS)
    );
    assert_eq!(
        repositories::list_character_assets(&conn, 2).unwrap().len(),
        1
    );

    save(&conn, &complete(1, Source::Assets), Some(ASSETS)).unwrap();
    save(&conn, &complete(1, Source::Skills), Some(SKILLS)).unwrap();
    clear(&conn, 1).unwrap();
    assert!(list(&conn, 1).unwrap().is_empty());
    assert!(repositories::list_character_assets(&conn, 1)
        .unwrap()
        .is_empty());
    assert!(repositories::list_character_skills(&conn, 1)
        .unwrap()
        .is_empty());
    assert_eq!(list(&conn, 2).unwrap(), vec![complete(2, Source::Assets)]);
}

#[test]
fn decision_coverage_character_removal_cascades_and_rejects_delayed_write() {
    let conn = db::open_in_memory().unwrap();
    seed_characters(&conn);
    let deleted = complete(1, Source::Assets);
    let cascaded = complete(2, Source::Assets);
    let retained = complete(3, Source::Assets);
    for record in [&deleted, &cascaded, &retained] {
        save(&conn, record, Some(ASSETS)).unwrap();
    }

    assert!(repositories::delete_character(&conn, deleted.owner).unwrap());
    conn.execute(
        "DELETE FROM characters WHERE character_id = ?1",
        [cascaded.owner],
    )
    .unwrap();
    for record in [&deleted, &cascaded] {
        assert!(list(&conn, record.owner).unwrap().is_empty());
        assert!(payload(&conn, record.owner, record.source)
            .unwrap()
            .is_none());
        assert!(save(&conn, record, Some(ASSETS)).is_err());
        assert!(repositories::list_character_assets(&conn, record.owner)
            .unwrap()
            .is_empty());
    }
    assert_eq!(list(&conn, retained.owner).unwrap(), vec![retained]);
}

#[test]
fn decision_coverage_rolls_back_metadata_and_cache_together() {
    let conn = db::open_in_memory().unwrap();
    seed_characters(&conn);
    let original = complete(1, Source::Assets);
    save(&conn, &original, Some(ASSETS)).unwrap();
    let next = Record {
        requested_at: TIME + 60,
        completed_at: TIME + 61,
        observed_at: Some(TIME + 61),
        count: 2,
        ..original.clone()
    };
    let duplicate_items = r#"[{"item_id":1},{"item_id":1}]"#;
    assert!(save(&conn, &next, Some(duplicate_items)).is_err());
    assert!(save(&conn, &next, None).is_err());
    assert_eq!(list(&conn, 1).unwrap(), vec![original]);
    assert_eq!(
        payload(&conn, 1, Source::Assets).unwrap().as_deref(),
        Some(ASSETS)
    );
    assert_eq!(
        repositories::list_character_assets(&conn, 1).unwrap()[0].quantity,
        3
    );
}

#[test]
fn decision_coverage_market_books_are_partitioned_by_region_and_type() {
    let conn = db::open_in_memory().unwrap();
    seed_characters(&conn);
    let a = Source::Market {
        region: 1,
        type_id: 2,
    };
    let b = Source::Market {
        region: 1,
        type_id: 3,
    };
    let c = Source::Market {
        region: 2,
        type_id: 2,
    };
    for source in [a, b, c] {
        save(&conn, &complete(1, source), Some("[{}]")).unwrap();
    }
    save(
        &conn,
        &Record {
            status: Status::WaitingToRetry,
            retry_at: Some(TIME + 180),
            pages: 0,
            ..complete(1, a)
        },
        None,
    )
    .unwrap();
    let rows = list(&conn, 1).unwrap();
    assert_eq!(rows[0].status, Status::WaitingToRetry);
    assert_eq!(rows[0].retry_at, Some(TIME + 180));
    assert_eq!(rows[0].pages, 0);
    assert_eq!(rows[1], complete(1, b));
    assert_eq!(rows[2], complete(1, c));
    assert!(payload(&conn, 2, a).unwrap().is_none());
}
