use super::*;
use crate::storage::{
    coverage::{self, Record, Source, Status},
    db,
    repositories::{self as repo, CharacterRow, TokenMetaRow},
};
use chrono::DateTime;

fn time(iso: &str) -> i64 {
    DateTime::parse_from_rfc3339(iso).unwrap().timestamp()
}
fn link(db: &Connection, state: &mut AppState, id: i64, name: &str) {
    let c = CharacterRow {
        character_id: id,
        name: name.into(),
        ..Default::default()
    };
    repo::upsert_character(db, &c).unwrap();
    state.characters.push(c);
    repo::set_token_meta(db,&TokenMetaRow{character_id:id, scopes:"esi-industry.read_character_jobs.v1 esi-skills.read_skills.v1 esi-skills.read_skillqueue.v1 esi-planets.manage_planets.v1".into(),..Default::default()}).unwrap();
}

fn jobs(db: &Connection, id: i64, end: &str, status: Status) {
    let json =
        serde_json::json!([{"job_id":901234567,"end_date":end,"status":"active"}]).to_string();
    coverage::save(
        db,
        &Record {
            owner: id,
            source: Source::Jobs,
            status,
            requested_at: 1,
            completed_at: 2,
            observed_at: Some(2),
            expires_at: None,
            retry_at: None,
            etag: None,
            pages: 1,
            expected: Some(1),
            count: 1,
        },
        Some(&json),
    )
    .unwrap();
}

#[test]
fn deadline_digest_two_days_sleep_restart_and_grouped_snooze() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("local.db");
    let mut db = db::open_db(&path).unwrap();
    let mut app = AppState::new(false);
    let mut digest = Digest::default();
    let eve = time("2026-10-31T21:00:00Z");
    let wake = time("2026-11-01T07:05:00Z");
    let opts = Options {
        quiet_start: 22,
        quiet_end: 7,
        local: false,
        lead_minutes: 15,
        ..Default::default()
    };
    digest.action = Some(Action::Options(opts));
    digest.sync(&app, Some(&mut db), eve).unwrap();
    for (id, name) in [(910000001, "Aster Vale"), (910000002, "Nova Lyra")] {
        link(&db, &mut app, id, name);
        jobs(&db, id, "2026-11-01T05:00:00Z", Status::Complete);
        digest.action = Some(Action::Toggle(id, Kind::Job, true));
        assert!(digest.sync(&app, Some(&mut db), eve).unwrap().is_empty());
    }
    let original = digest.calendar(&app, eve).unwrap();
    assert_eq!(original.matches("BEGIN:VEVENT").count(), 2);
    assert!(!original.contains("Aster") && !original.contains("910000001"));
    assert!(digest
        .sync(&app, Some(&mut db), wake - 3600)
        .unwrap()
        .is_empty());
    let group = digest.sync(&app, Some(&mut db), wake).unwrap();
    assert_eq!(group.len(), 2);
    let body = digest.body(&app, &group);
    assert!(body.contains("2") && !body.contains("Nova"));
    drop(db);
    let mut db = db::open_db(&path).unwrap();
    let mut digest = Digest::default();
    assert!(digest
        .sync(&app, Some(&mut db), wake + 1)
        .unwrap()
        .is_empty());
    assert_eq!(digest.inbox(), group);
    digest.action = Some(Action::Snooze(group.clone()));
    assert!(digest
        .sync(&app, Some(&mut db), wake + 2)
        .unwrap()
        .is_empty());
    assert!(digest
        .sync(&app, Some(&mut db), wake + 901)
        .unwrap()
        .is_empty());
    let again = digest.sync(&app, Some(&mut db), wake + 902).unwrap();
    assert_eq!(again.len(), 2);
    digest.action = Some(Action::Acknowledge(again));
    assert!(digest
        .sync(&app, Some(&mut db), wake + 903)
        .unwrap()
        .is_empty());
    assert!(digest.inbox().is_empty());
    jobs(&db, 910000001, "2026-11-01T13:00:00Z", Status::Complete);
    let changed = digest.sync(&app, Some(&mut db), wake + 6 * 3600).unwrap();
    assert_eq!(changed.len(), 1);
    let updated = digest.calendar(&app, eve).unwrap();
    assert!(updated.contains("SEQUENCE:1\r\n") && updated.contains("DTSTART:20261101T130000Z"));
    assert_eq!(
        original
            .lines()
            .filter(|s| s.starts_with("UID:"))
            .collect::<Vec<_>>(),
        updated
            .lines()
            .filter(|s| s.starts_with("UID:"))
            .collect::<Vec<_>>()
    );
    digest.action = Some(Action::Result(changed, notify::Outcome::Denied));
    assert!(digest
        .sync(&app, Some(&mut db), wake + 7 * 3600)
        .unwrap()
        .is_empty());
    assert_eq!(digest.inbox().len(), 1);
    assert_eq!(digest.inbox()[0].phase, Phase::Denied);
    digest.action = Some(Action::Toggle(910000001, Kind::Job, false));
    digest.sync(&app, Some(&mut db), wake + 8 * 3600).unwrap();
    assert_eq!(
        digest
            .calendar(&app, eve)
            .unwrap()
            .matches("STATUS:CANCELLED")
            .count(),
        1
    );
}

#[test]
fn deadline_digest_revocation_and_cascade_cancel_and_hide_pending_notices() {
    let mut db = db::open_in_memory().unwrap();
    let mut app = AppState::new(false);
    let mut digest = Digest::default();
    let now = time("2026-06-01T12:00:00Z");
    link(&db, &mut app, 7, "Alba");
    jobs(&db, 7, "2026-06-01T14:00:00Z", Status::Complete);
    digest.action = Some(Action::Toggle(7, Kind::Job, true));
    digest.sync(&app, Some(&mut db), now).unwrap();
    assert!(digest.calendar(&app, now).is_ok());
    jobs(&db, 7, "", Status::Revoked);
    assert!(digest
        .sync(&app, Some(&mut db), now + 7200)
        .unwrap()
        .is_empty());
    assert!(digest.calendar(&app, now).is_err());
    repo::delete_character(&db, 7).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM deadline_digest", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

// Windows takes its time zone from the system and ignores TZ.
#[cfg(unix)]
#[test]
fn deadline_digest_dst_folds_and_gaps_follow_wall_clock() {
    // An isolated process sets TZ before chrono can cache the machine's local zone.
    if std::env::var_os("VARDIS_DST_TEST").is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::deadlines::tests::deadline_digest_dst_folds_and_gaps_follow_wall_clock",
            ])
            .env("TZ", "America/New_York")
            .env("VARDIS_DST_TEST", "1")
            .output()
            .unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{result:?}"
        );
        return;
    }
    let opts = Options {
        local: true,
        quiet_start: 22,
        quiet_end: 2,
        ..Default::default()
    };
    for (start, end) in [
        ("2026-03-08T06:45:00Z", "2026-03-08T07:00:00Z"),
        ("2026-11-01T05:30:00Z", "2026-11-01T07:00:00Z"),
        ("2026-11-01T06:15:00Z", "2026-11-01T07:00:00Z"),
    ] {
        assert_eq!(opts.next_allowed(time(start)), time(end));
    }
}

fn subscribe(
    d: &mut Digest,
    db: &mut Connection,
    app: &AppState,
    id: i64,
    kind: Kind,
    now: i64,
) -> Vec<Claim> {
    d.action = Some(Action::Toggle(id, kind, true));
    d.sync(app, Some(db), now).unwrap()
}

#[test]
fn deadline_digest_last_skill_is_not_the_last_known_finish_and_scope_loss_cancels() {
    let mut db = db::open_in_memory().unwrap();
    let mut app = AppState::new(false);
    let now = time("2026-06-01T12:00:00Z");
    link(&db, &mut app, 7, "Aster Vale");
    let first = repo::SkillQueueRow {
        character_id: 7,
        skill_id: 34567890,
        finished_level: 1,
        finish_date: Some("2026-06-01T13:00:00Z".into()),
        ..Default::default()
    };
    let last = repo::SkillQueueRow {
        character_id: 7,
        skill_id: 34567890,
        finished_level: 2,
        queue_position: 1,
        ..Default::default()
    };
    repo::replace_skill_queue(&db, 7, &[first.clone(), last.clone()]).unwrap();
    let mut d = Digest::default();
    subscribe(&mut d, &mut db, &app, 7, Kind::Skill, now);
    subscribe(&mut d, &mut db, &app, 7, Kind::Queue, now);
    let calendar = d.calendar(&app, now).unwrap();
    assert!(calendar.contains("Skill finish") && !calendar.contains("Queue ends"));
    repo::replace_skill_queue(
        &db,
        7,
        &[
            first,
            repo::SkillQueueRow {
                finish_date: Some("2026-06-01T14:00:00Z".into()),
                ..last
            },
        ],
    )
    .unwrap();
    d.action = Some(Action::Preview);
    d.sync(&app, Some(&mut db), now).unwrap();
    let bytes = &d.preview.as_ref().unwrap().1;
    assert_eq!(bytes.matches("SUMMARY:Skill finish").count(), 2);
    assert_eq!(bytes.matches("SUMMARY:Queue ends").count(), 1);
    repo::set_token_meta(
        &db,
        &TokenMetaRow {
            character_id: 7,
            scopes: "esi-skills.read_skills.v1".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(d.sync(&app, Some(&mut db), now + 7200).unwrap().is_empty());
    assert!(d.preview.is_none() && d.pilots[&7].entries.is_empty());
    assert!(repo::list_skill_queue(&db, 7).unwrap().is_empty());
}

#[test]
fn deadline_digest_observed_colony_pins_survive_switch_but_not_denial() {
    use crate::app::state::{
        LoadState, PlanetSelection, PlanetaryData, SectionError, SelectedColonyDetail,
    };
    use crate::esi::models::{PlanetColony, PlanetColonyDetail, PlanetPin};
    let mut db = db::open_in_memory().unwrap();
    let mut app = AppState::new(false);
    let now = time("2026-06-01T12:00:00Z");
    link(&db, &mut app, 7, "Aster Vale");
    app.active_character_id = Some(7);
    let mut d = Digest::default();
    for id in [80, 81] {
        app.planetary = LoadState::Ready(PlanetaryData {
            colonies: Ok([80, 81]
                .map(|planet_id| PlanetColony {
                    planet_id,
                    ..Default::default()
                })
                .to_vec()),
            detail: Some(SelectedColonyDetail {
                selection: PlanetSelection {
                    character_id: 7,
                    planet_id: id,
                },
                result: Ok(PlanetColonyDetail {
                    pins: vec![PlanetPin {
                        pin_id: 3,
                        extractor_details: Some(Default::default()),
                        expiry_time: Some("2026-06-01T14:00:00Z".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            }),
        });
        subscribe(&mut d, &mut db, &app, 7, Kind::Colony, now);
    }
    app.active_character_id = None;
    d.sync(&app, Some(&mut db), now).unwrap();
    assert_eq!(
        d.calendar(&app, now)
            .unwrap()
            .matches("Extractor expiry")
            .count(),
        2
    );
    app.active_character_id = Some(7);
    app.planetary = LoadState::Ready(PlanetaryData {
        colonies: Err(SectionError {
            message: "Denied".into(),
            needs_reauthorize: true,
        }),
        detail: None,
    });
    assert!(d.sync(&app, Some(&mut db), now + 7200).unwrap().is_empty());
    assert!(d.calendar(&app, now).is_err());
}

#[test]
fn deadline_digest_fuel_provenance_and_lease_expiry() {
    use crate::corporation::{authority, fuel_clocks::*, PanelPayload};
    use crate::esi::models::{AssetItem, CorpStructure};
    let mut db = db::open_in_memory().unwrap();
    let mut app = AppState::new(false);
    let now = time("2026-06-01T12:00:00Z");
    link(&db, &mut app, 7, "Aster Vale");
    app.characters[0].corporation_id = 8;
    repo::upsert_character(&db, &app.characters[0]).unwrap();
    repo::set_token_meta(
        &db,
        &TokenMetaRow {
            character_id: 7,
            scopes: "esi-corporations.read_structures.v1 esi-assets.read_corporation_assets.v1"
                .into(),
            ..Default::default()
        },
    )
    .unwrap();
    let access = authority::load_snapshot(&db, 7, Some(8)).unwrap();
    let structures = PanelPayload::CorpStructures(vec![CorpStructure {
        structure_id: 91,
        type_id: METENOX_TYPE_ID,
        name: Some("Secret dock".into()),
        fuel_expires: Some("2026-06-01T14:00:00Z".into()),
        ..Default::default()
    }]);
    let assets = PanelPayload::CorpAssets(
        [(FUEL_BLOCK_TYPE_IDS[0], 10), (MAGMATIC_GAS_TYPE_ID, 450)]
            .into_iter()
            .map(|(type_id, quantity)| AssetItem {
                type_id,
                quantity,
                location_id: 91,
                location_type: "structure".into(),
                location_flag: "StructureFuel".into(),
                ..Default::default()
            })
            .collect(),
    );
    for p in [structures, assets] {
        assert!(authority::publish_payload(&db, &access, &p, now).unwrap());
    }
    let mut d = Digest::default();
    for k in [Kind::Modeled, Kind::Reported] {
        subscribe(&mut d, &mut db, &app, 7, k, now);
    }
    let snapshot = d.calendar(&app, now).unwrap();
    assert!(
        snapshot.contains("Modeled fuel estimate") && snapshot.contains("Reported fuel expiry")
    );
    assert!(!snapshot.contains("Secret") && !snapshot.contains("Aster"));
    assert_eq!(snapshot.matches("DTSTART:20260601T140000Z").count(), 2);
    assert!(d.sync(&app, Some(&mut db), now + 7200).unwrap().is_empty());
    assert!(d.calendar(&app, now).is_err());
    assert!(d.pilots[&7].problems[&Kind::Modeled].contains("Stale"));
}

#[test]
fn deadline_digest_claim_rechecks_grants_and_unavailable_falls_back() {
    let mut db = db::open_in_memory().unwrap();
    let mut app = AppState::new(false);
    let now = time("2026-06-01T12:00:00Z");
    link(&db, &mut app, 7, "Aster Vale");
    jobs(&db, 7, "2026-06-01T12:05:00Z", Status::Complete);
    let mut d = Digest {
        action: Some(Action::Options(Options {
            system: true,
            local: false,
            ..Default::default()
        })),
        ..Default::default()
    };
    d.sync(&app, Some(&mut db), now).unwrap();
    let due = subscribe(&mut d, &mut db, &app, 7, Kind::Job, now);
    assert_eq!(due.len(), 1);
    assert!(delivery::current(&db, &due, now).unwrap());
    assert!(!d.body(&app, &due).contains("Aster"));
    d.private_alert = true;
    assert!(d.body(&app, &due).contains("Aster"));
    d.action = Some(Action::Result(due.clone(), notify::Outcome::Unavailable));
    assert!(d.sync(&app, Some(&mut db), now + 1).unwrap().is_empty());
    assert_eq!(d.inbox()[0].phase, Phase::Unavailable);
    jobs(&db, 7, "2026-06-01T12:10:00Z", Status::Complete);
    let next = d.sync(&app, Some(&mut db), now + 2).unwrap();
    assert!(!delivery::current(&db, &due, now + 2).unwrap());
    assert!(delivery::current(&db, &next, now + 2).unwrap());
    jobs(&db, 7, "", Status::Revoked);
    assert!(!delivery::current(&db, &next, now + 3).unwrap());
    d.action = Some(Action::Result(next, notify::Outcome::Accepted));
    d.sync(&app, Some(&mut db), now + 3).unwrap();
    assert!(d.inbox().is_empty());
    app.deadlines = d;
    app.remove_character(7);
    assert!(app.deadlines.pilots.is_empty());
}

#[test]
fn deadline_digest_demo_ignores_live_database_export_and_system_permission() {
    use std::sync::{Arc, Mutex};
    let path = tempfile::tempdir().unwrap();
    let file = path.path().join("demo.ics");
    let db = Arc::new(Mutex::new(
        db::open_db(&path.path().join("live.db")).unwrap(),
    ));
    let before = db.lock().unwrap().total_changes();
    let mut app = AppState::new(true);
    app.deadlines.path = file.to_str().unwrap().into();
    for action in [
        Action::Permit,
        Action::Options(Options {
            system: true,
            ..Default::default()
        }),
        Action::Export,
    ] {
        app.deadlines.action = Some(action);
        app.update_deadlines(Some(&db), true, &egui::Context::default());
        assert!(!app.deadlines.busy());
    }
    assert!(!file.exists());
    assert_eq!(db.lock().unwrap().total_changes(), before);
}

#[test]
fn deadline_digest_after_sleep_completed_queue_differs_from_explicit_refusal() {
    let mut db = db::open_in_memory().unwrap();
    let mut app = AppState::new(false);
    let mut d = Digest::default();
    let evening = time("2026-06-01T21:00:00Z");
    d.action = Some(Action::Options(Options {
        local: false,
        ..Default::default()
    }));
    d.sync(&app, Some(&mut db), evening).unwrap();
    for id in [1, 2] {
        link(&db, &mut app, id, "Aster");
        let row = repo::SkillQueueRow {
            character_id: id,
            skill_id: 3,
            finished_level: 2,
            finish_date: Some("2026-06-02T06:00:00Z".into()),
            ..Default::default()
        };
        repo::replace_skill_queue(&db, id, &[row]).unwrap();
        assert!(subscribe(&mut d, &mut db, &app, id, Kind::Queue, evening).is_empty());
    }
    repo::replace_skill_queue(&db, 1, &[]).unwrap();
    let grant = repo::corp_grant_generation(&db, 2).unwrap();
    assert!(queue_refused(&db, 2, grant).unwrap());
    let due = d
        .sync(&app, Some(&mut db), time("2026-06-02T07:00:00Z"))
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].owner, 1);
    assert!(d.pilots[&2].entries.is_empty());
}

#[cfg(unix)]
#[test]
fn deadline_digest_export_requires_current_preview_and_resets_private_choice() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().canonicalize().unwrap().join("reminders.ics");
    let mut db = db::open_in_memory().unwrap();
    let mut app = AppState::new(false);
    let now = time("2026-06-01T12:00:00Z");
    let mut d = Digest {
        private_calendar: true,
        path: target.to_str().unwrap().into(),
        ..Default::default()
    };
    link(&db, &mut app, 7, "Aster Vale");
    jobs(&db, 7, "2026-06-01T14:00:00Z", Status::Complete);
    subscribe(&mut d, &mut db, &app, 7, Kind::Job, now);
    d.action = Some(Action::Preview);
    d.sync(&app, Some(&mut db), now).unwrap();
    assert!(d.preview.as_ref().unwrap().1.contains("Aster Vale"));
    jobs(&db, 7, "2026-06-01T15:00:00Z", Status::Complete);
    d.action = Some(Action::Export);
    d.sync(&app, Some(&mut db), now + 1).unwrap();
    assert!(d.preview.is_none() && !target.exists());
    d.action = Some(Action::Preview);
    d.sync(&app, Some(&mut db), now + 2).unwrap();
    let expected = d.preview.as_ref().unwrap().1.clone();
    d.action = Some(Action::Export);
    d.sync(&app, Some(&mut db), now + 3).unwrap();
    assert_eq!(std::fs::read_to_string(target).unwrap(), expected);
    assert!(d.preview.is_none() && !d.private_calendar);
}

#[test]
fn deadline_digest_atomic_claim_rolls_back_all_members_on_write_failure() {
    let mut db = db::open_in_memory().unwrap();
    let mut app = AppState::new(false);
    let mut d = Digest::default();
    let now = time("2026-06-01T12:00:00Z");
    d.action = Some(Action::Options(Options {
        local: false,
        ..Default::default()
    }));
    d.sync(&app, Some(&mut db), now).unwrap();
    for id in [1, 2] {
        link(&db, &mut app, id, "Aster");
        jobs(&db, id, "2026-06-01T14:00:00Z", Status::Complete);
        subscribe(&mut d, &mut db, &app, id, Kind::Job, now);
    }
    db.execute_batch(
        "CREATE TRIGGER fail_second BEFORE UPDATE ON deadline_digest
        WHEN NEW.character_id=2 BEGIN SELECT RAISE(ABORT,'scripted failure'); END;",
    )
    .unwrap();
    assert!(d.sync(&app, Some(&mut db), now + 7200).is_err());
    assert!(d.inbox().is_empty());
    db.execute_batch("DROP TRIGGER fail_second").unwrap();
    let mut other = Digest::default();
    let due = other.sync(&app, Some(&mut db), now + 7200).unwrap();
    assert_eq!(due.len(), 2);
    assert!(d.sync(&app, Some(&mut db), now + 7200).unwrap().is_empty());
    assert_eq!(d.inbox(), due);
}

/// Load one colony for pilot 7 on planet 80 the way the shell does:
/// the detail, its summary row, the time it was read and the
/// forecast built from it.
fn load_colony(
    app: &mut AppState,
    detail: crate::esi::models::PlanetColonyDetail,
    updated: i64,
    now: i64,
) {
    use crate::app::state::{LoadState, PlanetSelection, PlanetaryData, SelectedColonyDetail};
    use crate::esi::models::PlanetColony;
    let selection = PlanetSelection {
        character_id: 7,
        planet_id: 80,
    };
    app.planetary = LoadState::Ready(PlanetaryData {
        colonies: Ok(vec![PlanetColony {
            planet_id: 80,
            last_update: DateTime::from_timestamp(updated, 0).unwrap().to_rfc3339(),
            num_pins: detail.pins.len() as i64,
            ..Default::default()
        }]),
        detail: Some(SelectedColonyDetail {
            selection,
            result: Ok(detail),
        }),
    });
    app.colony_forecast.observed(selection, true, now);
    recompute(app, now);
}

/// The shell's forecast pass for the colony already loaded.
fn recompute(app: &mut AppState, now: i64) {
    let schematics = crate::names::planet_schematics::PlanetSchematicsRef::load_bundled().unwrap();
    app.colony_forecast
        .sync(&app.planetary, Some(7), Some(80), Some(&schematics), now);
}

fn colony_route(from: i64, to: i64, commodity: i64) -> crate::esi::models::PlanetRoute {
    crate::esi::models::PlanetRoute {
        source_pin_id: from,
        destination_pin_id: to,
        content_type_id: commodity,
        ..Default::default()
    }
}

fn colony_link(a: i64, b: i64) -> crate::esi::models::PlanetLink {
    crate::esi::models::PlanetLink {
        source_pin_id: a,
        destination_pin_id: b,
        link_level: 0,
    }
}

fn extractor_pin(pin_id: i64, install: i64, expiry: i64) -> crate::esi::models::PlanetPin {
    let stamp = |at: i64| DateTime::from_timestamp(at, 0).unwrap().to_rfc3339();
    crate::esi::models::PlanetPin {
        pin_id,
        type_id: 3068,
        install_time: stamp(install),
        expiry_time: Some(stamp(expiry)),
        extractor_details: Some(crate::esi::models::ExtractorDetails {
            product_type_id: Some(2268),
            qty_per_cycle: Some(1000),
            cycle_time: Some(3600),
        }),
        ..Default::default()
    }
}

/// One launchpad feeding one advanced factory running the bundled
/// Ukomi Superconductor schematic (ten of each input per hour).
fn factory_line(stock: i64) -> crate::esi::models::PlanetColonyDetail {
    use crate::esi::models::{PinContent, PlanetColonyDetail, PlanetPin};
    PlanetColonyDetail {
        pins: vec![
            PlanetPin {
                pin_id: 1,
                type_id: 2256,
                contents: [3691, 9838]
                    .map(|type_id| PinContent {
                        type_id,
                        amount: stock,
                    })
                    .to_vec(),
                ..Default::default()
            },
            PlanetPin {
                pin_id: 2,
                type_id: 2480,
                schematic_id: Some(89),
                ..Default::default()
            },
        ],
        links: vec![colony_link(1, 2)],
        routes: vec![
            colony_route(1, 2, 3691),
            colony_route(1, 2, 9838),
            colony_route(2, 1, 17136),
        ],
    }
}

fn visit_colony(app: &mut AppState, stock: i64, updated: i64, now: i64) {
    load_colony(app, factory_line(stock), updated, now);
}

fn visit_key(at: i64) -> String {
    format!("visit:80:{at}")
}

/// Live colony reminders of pilot 7: key, kind and time.
fn colony_entries(d: &Digest) -> Vec<(String, Kind, i64)> {
    d.pilots[&7]
        .entries
        .iter()
        .filter(|(_, e)| e.kind.subscription() == Kind::Colony && !e.cancelled)
        .map(|(key, e)| (key.clone(), e.kind, e.at))
        .collect()
}

fn visit_fixture_with(
    detail: crate::esi::models::PlanetColonyDetail,
    options: Options,
) -> (Connection, AppState, Digest, i64) {
    let mut db = db::open_in_memory().unwrap();
    let mut app = AppState::new(false);
    let now = time("2026-12-01T12:00:00Z");
    link(&db, &mut app, 7, "Aster Vale");
    app.active_character_id = Some(7);
    let mut d = Digest {
        action: Some(Action::Options(options)),
        ..Default::default()
    };
    d.sync(&app, Some(&mut db), now).unwrap();
    load_colony(&mut app, detail, now, now);
    assert!(subscribe(&mut d, &mut db, &app, 7, Kind::Colony, now).is_empty());
    (db, app, d, now)
}

fn visit_fixture(stock: i64) -> (Connection, AppState, Digest, i64) {
    visit_fixture_with(
        factory_line(stock),
        Options {
            local: false,
            ..Default::default()
        },
    )
}

#[test]
fn colony_intervention_visit_reminder_fires_once_and_clears_on_the_next_snapshot() {
    // 30 of each input at 10 per hour: the factory stalls in three hours.
    let (mut db, mut app, mut d, now) = visit_fixture(30);
    let first = visit_key(now + 3 * 3600);
    let visit = &d.pilots[&7].entries[&first];
    assert_eq!(visit.kind, Kind::Visit);
    assert_eq!(visit.at, now + 3 * 3600);
    assert_eq!(visit.observed, Some(now));
    assert_eq!(visit.cause, Some(Cause::Starvation));
    assert!(!visit.cancelled);
    // The colony subscription carries it; there is no separate toggle,
    // and the toggle names both things it switches.
    assert!(!Kind::ALL.contains(&Kind::Visit));
    assert_eq!(d.pilots[&7].enabled, [Kind::Colony].into());
    assert_eq!(
        Kind::Colony.toggle_label(),
        "Extractor expiry \u{00b7} colony visits"
    );
    assert!(Kind::ALL
        .iter()
        .filter(|k| **k != Kind::Colony)
        .all(|k| k.toggle_label() == k.label()));
    let calendar = d.calendar(&app, now).unwrap();
    assert_eq!(calendar.matches("Colony visit").count(), 1);
    assert!(calendar.contains("Forecast first extractor expiry"));
    assert!(!calendar.contains("Extractor expiry"));
    // A visit is a known deadline for the subscription it rides on.
    assert!(!d.pilots[&7].problems.contains_key(&Kind::Colony));

    // Fifteen minutes ahead of the stall the grouped reminder is due.
    assert!(d
        .sync(&app, Some(&mut db), now + 3 * 3600 - 16 * 60)
        .unwrap()
        .is_empty());
    let due = d
        .sync(&app, Some(&mut db), now + 3 * 3600 - 15 * 60)
        .unwrap();
    assert_eq!(due.len(), 1);
    assert!(d.body(&app, &due).contains("1 × Colony visit"));

    // A customs-office import shows on the next ESI snapshot. The
    // warning is resolved, so its reminder is withdrawn unasked.
    let later = now + 3 * 3600;
    visit_colony(&mut app, 4_000, later, later);
    d.sync(&app, Some(&mut db), later).unwrap();
    assert!(d.pilots[&7].entries[&first].cancelled);
    assert_eq!(d.inbox_count(), 0);
    assert!(colony_entries(&d).is_empty());

    // A later snapshot that stalls again is a new visit with its
    // own time; the resolved one stays withdrawn.
    let again = later + 3600;
    visit_colony(&mut app, 20, again, again);
    d.sync(&app, Some(&mut db), again).unwrap();
    assert_eq!(
        colony_entries(&d),
        vec![(visit_key(again + 2 * 3600), Kind::Visit, again + 2 * 3600)]
    );
    assert_eq!(
        d.pilots[&7].entries[&visit_key(again + 2 * 3600)].phase,
        Phase::Pending
    );
    assert!(d.pilots[&7].entries[&first].cancelled);
}

#[test]
fn colony_intervention_visit_reminder_never_fires_from_a_stale_or_revoked_observation() {
    use crate::app::colony_forecast::TRUSTED_OBSERVATION_SECS;
    use crate::app::state::{LoadState, PlanetaryData, SectionError};
    // 1,000 of each input: the stall is 100 hours out, past the
    // 72 hours an observation is trusted for.
    let (mut db, mut app, mut d, now) = visit_fixture(1_000);
    let first = visit_key(now + 100 * 3600);
    assert_eq!(d.pilots[&7].entries[&first].at, now + 100 * 3600);
    // Another pilot is active, so the colony is not loaded to
    // recompute. The saved reminder still ages out on its own.
    app.active_character_id = None;
    let edge = now + TRUSTED_OBSERVATION_SECS;
    assert!(d.sync(&app, Some(&mut db), edge).unwrap().is_empty());
    assert!(!d.pilots[&7].entries[&first].cancelled);
    assert!(d.sync(&app, Some(&mut db), edge + 1).unwrap().is_empty());
    assert!(d.pilots[&7].entries[&first].cancelled);
    // It stays silent when its forecast time arrives.
    assert!(d
        .sync(&app, Some(&mut db), now + 100 * 3600)
        .unwrap()
        .is_empty());
    assert_eq!(d.inbox_count(), 0);

    // A fresh read dates a new visit; losing the planets scope
    // removes it together with the colony subscription it rides on.
    let fresh = now + 80 * 3600;
    app.active_character_id = Some(7);
    visit_colony(&mut app, 1_000, fresh, fresh);
    d.sync(&app, Some(&mut db), fresh).unwrap();
    assert!(!d.pilots[&7].entries[&visit_key(fresh + 100 * 3600)].cancelled);
    app.planetary = LoadState::Ready(PlanetaryData {
        colonies: Err(SectionError {
            message: "Denied".into(),
            needs_reauthorize: true,
        }),
        detail: None,
    });
    assert!(d.sync(&app, Some(&mut db), fresh + 60).unwrap().is_empty());
    assert!(d.pilots[&7].entries.is_empty());

    // Unsubscribing withdraws a pending visit as well.
    let (mut db, app, mut d, now) = visit_fixture(30);
    d.action = Some(Action::Toggle(7, Kind::Colony, false));
    d.sync(&app, Some(&mut db), now).unwrap();
    assert!(d.pilots[&7].entries[&visit_key(now + 3 * 3600)].cancelled);
}

#[test]
fn colony_intervention_expired_observation_pauses_extractor_expiries_too() {
    use crate::app::colony_forecast::TRUSTED_OBSERVATION_SECS;
    use crate::app::state::{LoadState, PlanetSelection, PlanetaryData, SelectedColonyDetail};
    use crate::esi::models::{PlanetColony, PlanetColonyDetail};
    // Two extractors that expire ten and eleven minutes after the
    // read turns 72 hours and one second old. The colony's summary
    // carries no update time, so there is no forecast and each
    // expiry is its own reminder, as before #694.
    let mut db = db::open_in_memory().unwrap();
    let mut app = AppState::new(false);
    let read = time("2026-12-01T12:00:00Z");
    let lapsed = read + TRUSTED_OBSERVATION_SECS + 1;
    link(&db, &mut app, 7, "Aster Vale");
    app.active_character_id = Some(7);
    let mut d = Digest {
        action: Some(Action::Options(Options {
            local: false,
            lead_minutes: 5,
            ..Default::default()
        })),
        ..Default::default()
    };
    d.sync(&app, Some(&mut db), read).unwrap();
    let selection = PlanetSelection {
        character_id: 7,
        planet_id: 80,
    };
    app.planetary = LoadState::Ready(PlanetaryData {
        colonies: Ok(vec![PlanetColony {
            planet_id: 80,
            ..Default::default()
        }]),
        detail: Some(SelectedColonyDetail {
            selection,
            result: Ok(PlanetColonyDetail {
                pins: vec![
                    extractor_pin(3, read - 3600, lapsed + 600),
                    extractor_pin(4, read - 3600, lapsed + 660),
                ],
                ..Default::default()
            }),
        }),
    });
    app.colony_forecast.observed(selection, true, read);
    assert!(subscribe(&mut d, &mut db, &app, 7, Kind::Colony, read).is_empty());
    assert!(app.colony_forecast.current(Some(7), Some(80)).is_none());
    // Every colony reminder carries the time its colony was read.
    assert_eq!(
        colony_entries(&d),
        vec![
            ("pin:80:3".into(), Kind::Colony, lapsed + 600),
            ("pin:80:4".into(), Kind::Colony, lapsed + 660),
        ]
    );
    assert!(d.pilots[&7]
        .entries
        .values()
        .all(|e| e.observed == Some(read)));

    // At 72 hours exactly the read is still trusted. One second
    // later both reminders are withdrawn, with the colony still
    // loaded from that same old read.
    assert!(d.sync(&app, Some(&mut db), lapsed - 1).unwrap().is_empty());
    assert_eq!(colony_entries(&d).len(), 2);
    assert!(d.sync(&app, Some(&mut db), lapsed).unwrap().is_empty());
    assert!(colony_entries(&d).is_empty());
    assert_eq!(
        d.pilots[&7].problems.get(&Kind::Colony).copied(),
        Some("No colony read in 72 h · reminders paused · open Planets")
    );
    // Neither enters the inbox when its lead time arrives, nor at
    // the expiries themselves.
    for at in [lapsed + 300, lapsed + 360, lapsed + 600, lapsed + 660] {
        assert!(d.sync(&app, Some(&mut db), at).unwrap().is_empty());
    }
    assert_eq!(d.inbox_count(), 0);
    // The saved ledger alone, with the colony not loaded, stays
    // paused the same way.
    app.active_character_id = None;
    assert!(d
        .sync(&app, Some(&mut db), lapsed + 661)
        .unwrap()
        .is_empty());
    assert!(colony_entries(&d).is_empty());

    // A reminder saved before observation times existed has none,
    // and is paused until the colony is read again.
    let mut legacy = db::open_in_memory().unwrap();
    let mut app = AppState::new(false);
    link(&legacy, &mut app, 7, "Aster Vale");
    repo::save_deadline_ledger(
        &legacy,
        7,
        &serde_json::json!({
            "enabled": ["Colony"], "namespace": "fictional",
            "grant": repo::corp_grant_generation(&legacy, 7).unwrap(),
            "entries": {"pin:80:3": {"kind": "Colony", "at": read + 600, "observed": null,
                "phase": "Pending", "cancelled": false, "sequence": 0, "attempt": 0}}
        })
        .to_string(),
    )
    .unwrap();
    let mut d = Digest {
        action: Some(Action::Options(Options {
            local: false,
            ..Default::default()
        })),
        ..Default::default()
    };
    assert!(d.sync(&app, Some(&mut legacy), read).unwrap().is_empty());
    assert!(d.pilots[&7].entries["pin:80:3"].cancelled);

    // A new read of the same colony brings a paused reminder back.
    let (mut db, mut app, mut d, now) = visit_fixture_with(
        PlanetColonyDetail {
            pins: vec![extractor_pin(
                3,
                time("2026-12-01T11:00:00Z"),
                time("2026-12-05T12:00:00Z"),
            )],
            ..Default::default()
        },
        Options {
            local: false,
            ..Default::default()
        },
    );
    let expiry = now + 96 * 3600;
    let later = now + TRUSTED_OBSERVATION_SECS + 1;
    d.sync(&app, Some(&mut db), later).unwrap();
    assert!(colony_entries(&d).is_empty());
    app.colony_forecast.observed(
        PlanetSelection {
            character_id: 7,
            planet_id: 80,
        },
        true,
        later,
    );
    recompute(&mut app, later);
    d.sync(&app, Some(&mut db), later).unwrap();
    assert_eq!(colony_entries(&d).len(), 1);
    assert_eq!(colony_entries(&d)[0].2, expiry);
    assert_eq!(
        d.sync(&app, Some(&mut db), expiry - 15 * 60).unwrap().len(),
        1
    );
}

#[test]
fn colony_intervention_acknowledged_overflow_stays_acknowledged_while_unchanged() {
    use crate::esi::models::{PinContent, PlanetColonyDetail, PlanetPin};
    // A launchpad with room for less than one cycle and an
    // extractor that delivers into it every hour for four days.
    let now = time("2026-12-01T12:00:00Z");
    let detail = PlanetColonyDetail {
        pins: vec![
            PlanetPin {
                pin_id: 1,
                type_id: 2256,
                contents: vec![PinContent {
                    type_id: 2268,
                    amount: 1_999_990,
                }],
                ..Default::default()
            },
            extractor_pin(2, now, now + 96 * 3600),
        ],
        links: vec![colony_link(1, 2)],
        routes: vec![colony_route(2, 1, 2268)],
    };
    let (mut db, mut app, mut d, now) = visit_fixture_with(
        detail,
        Options {
            local: false,
            ..Default::default()
        },
    );
    // The first delivery, an hour in, is refused. The expiry four
    // days out is a second visit.
    let overflow = visit_key(now + 3600);
    let expiry = visit_key(now + 96 * 3600);
    let both = vec![
        (overflow.clone(), Kind::Visit, now + 3600),
        (expiry.clone(), Kind::Visit, now + 96 * 3600),
    ];
    assert_eq!(colony_entries(&d), both);
    assert_eq!(d.pilots[&7].entries[&overflow].cause, Some(Cause::Overflow));
    assert_eq!(d.pilots[&7].entries[&expiry].cause, Some(Cause::Expiry));

    let due = d.sync(&app, Some(&mut db), now + 3600 - 15 * 60).unwrap();
    assert_eq!(due.len(), 1);
    d.action = Some(Action::Acknowledge(due));
    d.sync(&app, Some(&mut db), now + 3600 - 15 * 60).unwrap();
    assert_eq!(d.pilots[&7].entries[&overflow].phase, Phase::Acknowledged);

    // Every hour another delivery is refused. The forecast is
    // recomputed each time, the colony is unchanged, and the
    // acknowledged visit keeps its time and stays acknowledged.
    for hours in 1..=6 {
        let tick = now + hours * 3600 + 120;
        recompute(&mut app, tick);
        assert!(
            d.sync(&app, Some(&mut db), tick).unwrap().is_empty(),
            "re-alerted after {hours} h"
        );
        assert_eq!(colony_entries(&d), both, "after {hours} h");
        assert_eq!(d.pilots[&7].entries[&overflow].phase, Phase::Acknowledged);
    }
    assert_eq!(d.inbox_count(), 0);
}
