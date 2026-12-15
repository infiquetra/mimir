//! How honest the order schedule is about its evidence (#693).
//! Every test here is one of the `production_deadline` cases.

use super::*;
use crate::app::state::{BlueprintsData, IndustryJobsData, SectionError, SkillsData};
use crate::esi::models::Skill;
use crate::pantry::readiness::{Reservation, StationPlan};
use crate::storage::coverage::{Record, Status as Read};
use crate::storage::repositories::CharacterRow;

/// 30 Nov 2026 12:00 UTC.
const NOW: i64 = 1_796_040_000;
const ARIA: i64 = 7;
const MARCUS: i64 = 8;

const HULL: i64 = 3001;
const PART: i64 = 3004;
const ORE: i64 = 34;
const HULL_BLUEPRINT: i64 = 1001;
const PART_BLUEPRINT: i64 = 1004;

/// HULL needs two PART and ten ORE and takes an hour; PART needs
/// one ORE and takes an hour.
fn industry() -> IndustryRef {
    IndustryRef::from_json(
        r#"{
          "activities": [
            {"typeId": 1001, "activityId": 1, "time": 3600},
            {"typeId": 1004, "activityId": 1, "time": 3600}
          ],
          "materials": [
            {"typeId": 1001, "activityId": 1, "materialTypeId": 3004, "quantity": 2},
            {"typeId": 1001, "activityId": 1, "materialTypeId": 34, "quantity": 10},
            {"typeId": 1004, "activityId": 1, "materialTypeId": 34, "quantity": 1}
          ],
          "products": [
            {"typeId": 1001, "activityId": 1, "productTypeId": 3001, "quantity": 1},
            {"typeId": 1004, "activityId": 1, "productTypeId": 3004, "quantity": 1}
          ]
        }"#,
    )
    .expect("fixture parses")
}

fn original(item_id: i64, type_id: i64) -> CharacterBlueprint {
    CharacterBlueprint {
        item_id,
        type_id,
        quantity: -1,
        runs: -1,
        ..Default::default()
    }
}

fn lists(jobs: Vec<IndustryJob>, blueprints: Vec<CharacterBlueprint>) -> IndustryData {
    IndustryData {
        jobs: Ok(IndustryJobsData {
            jobs,
            truncated: false,
        }),
        blueprints: Ok(BlueprintsData {
            blueprints,
            truncated: false,
        }),
    }
}

fn skills(levels: &[(i64, i32)]) -> CharacterSkills {
    CharacterSkills {
        skills: levels
            .iter()
            .map(|&(skill_id, level)| Skill {
                skill_id,
                active_skill_level: level,
                trained_skill_level: level,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn read(owner: i64, source: Source, at: i64) -> ((i64, Source), Record) {
    (
        (owner, source),
        Record {
            owner,
            source,
            status: Read::Complete,
            requested_at: at,
            completed_at: at,
            observed_at: Some(at),
            expires_at: Some(at + 3_600),
            retry_at: None,
            etag: None,
            pages: 1,
            expected: Some(1),
            count: 1,
        },
    )
}

/// A live app (not the demo) with two pilots. Aria is active and
/// holds both blueprints; every list and skill sheet was read now.
fn live() -> AppState {
    let mut state = AppState::new(false);
    state.scout.clock = Some(NOW);
    state.coverage.clock = Some(NOW);
    state.characters = [(ARIA, "Aria Voss"), (MARCUS, "Marcus Hale")]
        .into_iter()
        .map(|(character_id, name)| CharacterRow {
            character_id,
            name: name.into(),
            ..Default::default()
        })
        .collect();
    state.active_character_id = Some(ARIA);
    state.skills = LoadState::Ready(SkillsData {
        skills: skills(&[]),
        queue: Vec::new(),
    });
    state.coverage.skills.insert(MARCUS, skills(&[]));
    for pilot in [ARIA, MARCUS] {
        state
            .coverage
            .records
            .extend([read(pilot, Source::Skills, NOW)]);
    }
    state.industry_chain_selected_type_id = Some(HULL);
    state.industry_chain_quantity = "2".into();
    let scheduler = &mut state.slot_scheduler;
    scheduler.open = true;
    scheduler.deadline = "2026-12-01 00:00".into();
    scheduler.note_industry(
        ARIA,
        &lists(
            Vec::new(),
            vec![original(501, HULL_BLUEPRINT), original(502, PART_BLUEPRINT)],
        ),
        NOW,
        NOW,
    );
    scheduler.note_industry(
        MARCUS,
        &lists(Vec::new(), vec![original(503, PART_BLUEPRINT)]),
        NOW,
        NOW,
    );
    state
}

fn solve_now(state: &mut AppState) -> std::sync::Arc<Report> {
    state.slot_scheduler.touch();
    state.sync_slot_scheduler(Some(&industry()), None, &|_| "Industry".into(), NOW);
    state
        .slot_scheduler
        .report
        .clone()
        .expect("an open panel with an order has a report")
}

#[test]
fn production_deadline_current_evidence_gives_a_plain_verdict() {
    let mut state = live();
    let report = solve_now(&mut state);
    assert!(report.doubts.is_empty(), "{:?}", report.doubts);
    assert!(report.pilots.iter().all(|row| row.gap.is_none()));
    // Four PART across two originals take two hours, then two HULL
    // on one original take two more.
    assert_eq!(report.schedule.finish, Some(NOW + 4 * 3_600));
    assert!(matches!(report.status(), Status::OnTime { .. }));
}

#[test]
fn production_deadline_stale_or_offline_evidence_is_never_a_plain_verdict() {
    // Jobs and blueprints read more than an hour ago.
    let mut state = live();
    let old = NOW - INDUSTRY_FRESH_SECS - 1;
    state.slot_scheduler.note_industry(
        MARCUS,
        &lists(Vec::new(), vec![original(503, PART_BLUEPRINT)]),
        old,
        old,
    );
    let report = solve_now(&mut state);
    assert_eq!(report.doubts, [Doubt::StaleIndustry { pilot: MARCUS }]);
    assert_eq!(report.status(), Status::Unverified);
    assert!(report.schedule.finish.is_some(), "the plan is still shown");

    // A list whose read time is unknown counts as stale, not fresh.
    let mut state = live();
    state.slot_scheduler.note_industry(
        ARIA,
        &lists(
            Vec::new(),
            vec![original(501, HULL_BLUEPRINT), original(502, PART_BLUEPRINT)],
        ),
        0,
        NOW,
    );
    assert_eq!(solve_now(&mut state).status(), Status::Unverified);

    // A skill sheet past its expiry.
    let mut state = live();
    state
        .coverage
        .records
        .extend([read(ARIA, Source::Skills, NOW - 7_200)]);
    let report = solve_now(&mut state);
    assert_eq!(report.doubts, [Doubt::StaleSkills { pilot: ARIA }]);
    assert_eq!(report.status(), Status::Unverified);

    // Offline: nothing can be refreshed, so nothing is confirmed.
    let mut state = live();
    state.offline = true;
    let report = solve_now(&mut state);
    assert!(report.doubts.contains(&Doubt::Offline));
    assert_eq!(report.status(), Status::Unverified);

    // A pilot left out of the schedule raises no doubt about it.
    let mut state = live();
    state.slot_scheduler.note_industry(
        MARCUS,
        &lists(Vec::new(), vec![original(503, PART_BLUEPRINT)]),
        old,
        old,
    );
    state.slot_scheduler.left_out.insert(MARCUS);
    let report = solve_now(&mut state);
    assert!(report.doubts.is_empty());
    assert_eq!(report.schedule.finish, Some(NOW + 6 * 3_600));
}

#[test]
fn production_deadline_unread_or_incomplete_pilots_are_left_out() {
    fn failed<T>() -> Result<T, SectionError> {
        Err(SectionError {
            message: "unavailable".into(),
            needs_reauthorize: true,
        })
    }
    let part = || vec![original(503, PART_BLUEPRINT)];
    let cases: [(Gap, Option<IndustryData>, bool); 5] = [
        (Gap::Industry, None, true),
        (
            Gap::Jobs,
            Some(IndustryData {
                jobs: failed(),
                blueprints: Ok(BlueprintsData {
                    blueprints: part(),
                    truncated: false,
                }),
            }),
            true,
        ),
        (
            Gap::Blueprints,
            Some(IndustryData {
                jobs: Ok(IndustryJobsData::default()),
                blueprints: failed(),
            }),
            true,
        ),
        (
            Gap::Partial,
            Some(IndustryData {
                jobs: Ok(IndustryJobsData::default()),
                blueprints: Ok(BlueprintsData {
                    blueprints: part(),
                    truncated: true,
                }),
            }),
            true,
        ),
        (Gap::Skills, Some(lists(Vec::new(), part())), false),
    ];
    for (gap, industry, skilled) in cases {
        let mut state = live();
        state.slot_scheduler.forget(MARCUS);
        if let Some(industry) = &industry {
            state
                .slot_scheduler
                .note_industry(MARCUS, industry, NOW, NOW);
        }
        if !skilled {
            state.coverage.skills.remove(&MARCUS);
        }
        let report = solve_now(&mut state);
        let row = report.pilots.iter().find(|row| row.id == MARCUS).unwrap();
        assert_eq!(row.gap, Some(gap));
        assert!(!gap.label().is_empty());
        // Nothing of the unread pilot's is scheduled: Aria's one PART
        // original does all four runs.
        assert!(report.schedule.jobs.iter().all(|job| job.pilot == ARIA));
        assert_eq!(report.schedule.finish, Some(NOW + 6 * 3_600), "{gap:?}");
    }

    // With no readable pilot there is no finish time at all.
    let mut state = live();
    state.slot_scheduler.forget(ARIA);
    state.slot_scheduler.forget(MARCUS);
    let report = solve_now(&mut state);
    assert_eq!(report.schedule.finish, None);
    assert_eq!(report.status(), Status::Blocked);
}

fn stocked(state: &mut AppState, owner: i64, units: i64, seen: i64) {
    let station = state.basket.hub.destination.station;
    let mut pantry = state.pantry.as_ready().cloned().unwrap_or_default();
    pantry.station_stock.units.insert(
        StockKey {
            kind: PART,
            owner,
            station,
        },
        units,
    );
    pantry.observed.insert(owner, seen);
    state.pantry = LoadState::Ready(pantry);
    state.station_ledger.get_or_insert_with(Vec::new);
}

#[test]
fn production_deadline_stock_is_counted_only_when_it_can_be_trusted() {
    // Off by default: stock on hand changes nothing.
    let mut state = live();
    stocked(&mut state, ARIA, 4, NOW);
    stocked(&mut state, MARCUS, 0, NOW);
    let report = solve_now(&mut state);
    assert_eq!(report.stock, StockUse::Off);
    assert_eq!(report.schedule.finish, Some(NOW + 4 * 3_600));

    // Opted in and current: four PART on hand skip that stage.
    state.slot_scheduler.use_stock = true;
    let report = solve_now(&mut state);
    assert_eq!(report.stock, StockUse::Used);
    assert_eq!(report.schedule.from_stock.get(&PART), Some(&4));
    assert_eq!(report.schedule.finish, Some(NOW + 2 * 3_600));

    // A protected floor and another plan's claim are not free stock.
    let station = state.basket.hub.destination.station;
    let key = StockKey {
        kind: PART,
        owner: ARIA,
        station,
    };
    state.station_ledger = Some(vec![Reservation {
        plan: StationPlan {
            pilot: ARIA,
            destination: station,
            protected: [(PART, 1)].into(),
            ..Default::default()
        },
        claims: [(key, 2)].into(),
    }]);
    let report = solve_now(&mut state);
    assert_eq!(report.schedule.from_stock.get(&PART), Some(&1));

    // Each way stock can be untrustworthy withholds all of it.
    type Spoil = fn(&mut AppState);
    let spoils: [Spoil; 6] = [
        |state| state.pantry = LoadState::Empty,
        |state| state.station_ledger = None,
        |state| stocked(state, MARCUS, 0, NOW - STOCK_FRESH_SECS),
        |state| {
            if let LoadState::Ready(pantry) = &mut state.pantry {
                pantry.observed.remove(&MARCUS);
            }
        },
        |state| {
            if let LoadState::Ready(pantry) = &mut state.pantry {
                pantry.step_up_character_ids.push(ARIA);
            }
        },
        |state| {
            if let LoadState::Ready(pantry) = &mut state.pantry {
                pantry.station_stock.uncertain.insert((ARIA, PART));
            }
        },
    ];
    for (at, spoil) in spoils.into_iter().enumerate() {
        let mut state = live();
        stocked(&mut state, ARIA, 4, NOW);
        stocked(&mut state, MARCUS, 0, NOW);
        state.slot_scheduler.use_stock = true;
        spoil(&mut state);
        let report = solve_now(&mut state);
        assert!(
            matches!(report.stock, StockUse::Unverified(_)),
            "case {at}: {:?}",
            report.stock
        );
        assert!(report.schedule.from_stock.is_empty(), "case {at}");
        assert_eq!(report.schedule.finish, Some(NOW + 4 * 3_600), "case {at}");
    }
}

#[test]
fn production_deadline_live_jobs_hold_slots_until_they_are_known_to_end() {
    let job = |status: &str, end: &str| IndustryJob {
        activity_id: 1,
        blueprint_id: 900,
        blueprint_type_id: 9_000,
        runs: 1,
        status: status.into(),
        end_date: end.into(),
        ..Default::default()
    };
    let jobs = [
        job("active", "2026-11-30T14:00:00Z"),
        job("active", "not a time"),
        job("paused", "2026-11-30T14:00:00Z"),
        job("ready", "2026-11-20T14:00:00Z"),
        job("delivered", "2026-11-20T14:00:00Z"),
        job("cancelled", "2026-11-20T14:00:00Z"),
        job("reverted", "2026-11-20T14:00:00Z"),
    ];
    let live = live_jobs(ARIA, &jobs);
    assert_eq!(
        live.iter().map(|job| job.state).collect::<Vec<_>>(),
        [
            LiveState::Active,
            // No readable end: held like a paused job.
            LiveState::Paused,
            LiveState::Paused,
            LiveState::Ready,
        ]
    );
    assert_eq!(live[0].end, Some(NOW + 2 * 3_600));
    assert!(live.iter().all(|job| job.owner == ARIA));

    // A running job in Aria's only slot delays her work by its
    // remaining two hours, and the free-slot count says so.
    let mut state = live_state_with_job(job("active", "2026-11-30T14:00:00Z"));
    state.slot_scheduler.left_out.insert(MARCUS);
    let report = solve_now(&mut state);
    let row = report.pilots.iter().find(|row| row.id == ARIA).unwrap();
    assert_eq!(row.slots[0], (0, 1));
    assert_eq!(report.schedule.finish, Some(NOW + 8 * 3_600));

    // A paused job never frees the slot, so nothing gets a time.
    let mut state = live_state_with_job(job("paused", "2026-11-30T14:00:00Z"));
    state.slot_scheduler.left_out.insert(MARCUS);
    let report = solve_now(&mut state);
    assert_eq!(report.schedule.finish, None);
    assert_eq!(report.status(), Status::Blocked);
}

fn live_state_with_job(job: IndustryJob) -> AppState {
    let mut state = live();
    state.slot_scheduler.note_industry(
        ARIA,
        &lists(
            vec![job],
            vec![original(501, HULL_BLUEPRINT), original(502, PART_BLUEPRINT)],
        ),
        NOW,
        NOW,
    );
    state
}

#[test]
fn production_deadline_order_lines_and_deadline_inputs() {
    assert_eq!(parse_deadline(""), Ok(None));
    assert_eq!(parse_deadline("  "), Ok(None));
    assert_eq!(parse_deadline("2026-11-30 12:00"), Ok(Some(NOW)));
    assert_eq!(parse_deadline("2026-11-30T12:00"), Ok(Some(NOW)));
    assert_eq!(parse_deadline("tomorrow"), Err(BadDeadline));
    assert_eq!(parse_deadline("2026-13-40 12:00"), Err(BadDeadline));
    assert_eq!(parse_bonus("0"), Some(0.0));
    assert_eq!(parse_bonus(" 25 "), Some(0.25));
    for bad in ["", "-1", "100", "NaN", "inf", "ten"] {
        assert_eq!(parse_bonus(bad), None, "{bad}");
    }

    let mut scheduler = SlotScheduler::default();
    assert!(!scheduler.add_line(0, 1));
    assert!(!scheduler.add_line(HULL, 0));
    assert!(scheduler.add_line(HULL, 2));
    assert!(scheduler.add_line(HULL, 3), "a repeat merges");
    assert_eq!(
        scheduler.lines,
        [Order {
            product: HULL,
            quantity: 5
        }]
    );
    for product in 1..MAX_LINES as i64 {
        assert!(scheduler.add_line(HULL + product, 1));
    }
    assert!(!scheduler.add_line(9_999, 1), "the list is bounded");

    // Explicit lines replace the production chain's selection, and
    // two lines share the PART stage and the one HULL original.
    let mut state = live();
    state.slot_scheduler.add_line(HULL, 1);
    state.slot_scheduler.add_line(PART, 2);
    let report = solve_now(&mut state);
    assert!(!report.implicit);
    assert_eq!(report.orders.len(), 2);
    let parts: i64 = report
        .schedule
        .jobs
        .iter()
        .filter(|job| job.product == PART)
        .map(|job| job.runs)
        .sum();
    assert_eq!(parts, 4, "two for the hull and two ordered");

    // An unreadable deadline draws no deadline verdict.
    let mut state = live();
    state.slot_scheduler.deadline = "soon".into();
    let report = solve_now(&mut state);
    assert_eq!(report.deadline, None);
    assert_eq!(report.status(), Status::Finishes);
    // A deadline already missed.
    state.slot_scheduler.deadline = "2026-11-30 13:00".into();
    assert_eq!(
        solve_now(&mut state).status(),
        Status::Late { by: 3 * 3_600 }
    );
}

#[test]
fn production_deadline_buying_instead_is_priced_only_from_a_whole_quote() {
    use crate::esi::endpoints::basket::Book;
    use crate::esi::models::RegionalOrder;
    use crate::industry_dag::make_vs_buy::basket::Snapshot;

    let mut state = live();
    let report = solve_now(&mut state);
    let alternative = &report.schedule.alternatives[0];
    assert_eq!(alternative.buy, PART);
    assert_eq!(alternative.saved, Some(2 * 3_600));
    assert_eq!(report.extra_isk, [None], "no quote, no price");

    let destination = state.basket.hub.destination;
    let book = |type_id: i64, price: f64, units: i64| {
        (
            type_id,
            Book {
                orders: vec![RegionalOrder {
                    type_id,
                    location_id: destination.station,
                    is_buy_order: false,
                    price,
                    volume_remain: units,
                    min_volume: 1,
                    ..Default::default()
                }],
                observed_at: NOW - 60,
                expires_at: NOW + 240,
                pages: 1,
                expected: 1,
                issue: None,
            },
        )
    };
    // Four PART at 100 replace four ORE at 5: 380 more.
    state.basket.snapshot = Some(std::sync::Arc::new(Snapshot {
        destination,
        books: [book(PART, 100.0, 10), book(ORE, 5.0, 1_000)].into(),
    }));
    assert_eq!(solve_now(&mut state).extra_isk, [Some(380.0)]);

    // Asks that cannot fill the line leave it unpriced.
    state.basket.snapshot = Some(std::sync::Arc::new(Snapshot {
        destination,
        books: [book(PART, 100.0, 3), book(ORE, 5.0, 1_000)].into(),
    }));
    assert_eq!(solve_now(&mut state).extra_isk, [None]);

    // Choosing it moves the product to the purchases, as a what-if
    // that never touches stock.
    state.slot_scheduler.buy.insert(PART);
    let report = solve_now(&mut state);
    assert_eq!(report.schedule.finish, Some(NOW + 2 * 3_600));
    assert!(report
        .schedule
        .purchases
        .iter()
        .any(|&(kind, units)| kind == PART && units == 4));
    assert!(report.schedule.from_stock.is_empty());
}

#[test]
fn production_deadline_schedule_is_recomputed_only_when_inputs_change() {
    let mut state = live();
    let industry = industry();
    let name = |_: i64| "Industry".to_owned();
    assert!(state.sync_slot_scheduler(Some(&industry), None, &name, NOW));
    let first = state.slot_scheduler.report.clone().unwrap();
    // Same second, same inputs: nothing is gathered or solved.
    assert!(!state.sync_slot_scheduler(Some(&industry), None, &name, NOW));
    // A later second inside the same minute gathers but keeps the
    // result, so identical inputs give an identical schedule.
    assert!(!state.sync_slot_scheduler(Some(&industry), None, &name, NOW + 30));
    assert!(std::sync::Arc::ptr_eq(
        &first,
        state.slot_scheduler.report.as_ref().unwrap()
    ));
    // The next minute moves the start.
    assert!(state.sync_slot_scheduler(Some(&industry), None, &name, NOW + 60));
    assert_eq!(state.slot_scheduler.report.as_ref().unwrap().now, NOW + 60);
    // The order changing is seen without a touch.
    state.industry_chain_quantity = "3".into();
    assert!(state.sync_slot_scheduler(Some(&industry), None, &name, NOW + 60));
    // Closing the panel drops the report; nothing runs while closed.
    state.slot_scheduler.open = false;
    assert!(state.sync_slot_scheduler(Some(&industry), None, &name, NOW + 60));
    assert!(state.slot_scheduler.report.is_none());
    assert!(!state.sync_slot_scheduler(Some(&industry), None, &name, NOW + 120));
    // No order, no report.
    state.slot_scheduler.open = true;
    state.industry_chain_selected_type_id = None;
    assert!(!state.sync_slot_scheduler(Some(&industry), None, &name, NOW + 120));
    assert!(state.slot_scheduler.report.is_none());
    // No industry data, no report.
    state.industry_chain_selected_type_id = Some(HULL);
    assert!(!state.sync_slot_scheduler(None, None, &name, NOW + 120));
    assert!(state.slot_scheduler.report.is_none());
}

#[test]
fn production_deadline_a_removed_pilot_or_mode_switch_leaves_nothing_behind() {
    let mut state = live();
    solve_now(&mut state);
    state.slot_scheduler.left_out.insert(MARCUS);
    state.remove_character(MARCUS);
    assert!(!state.slot_scheduler.knows(MARCUS));
    assert!(state.slot_scheduler.left_out.is_empty());
    assert!(state.slot_scheduler.report.is_none());
    assert!(state.slot_scheduler.knows(ARIA));

    // A pilot who left the roster some other way is dropped on the
    // next pass.
    state
        .slot_scheduler
        .note_industry(99, &lists(Vec::new(), Vec::new()), NOW, NOW);
    solve_now(&mut state);
    assert!(!state.slot_scheduler.knows(99));

    state.slot_scheduler.buy.insert(PART);
    state.slot_scheduler.add_line(HULL, 1);
    state.reset_for_mode_switch();
    let scheduler = &state.slot_scheduler;
    assert!(!scheduler.open && scheduler.lines.is_empty() && scheduler.buy.is_empty());
    assert!(!scheduler.knows(ARIA) && scheduler.report.is_none());
}

#[test]
fn production_deadline_job_skill_requirements_come_from_the_bundled_data() {
    let skills = JobSkills::from_json(
        r#"{
          "skills": [
            {"typeId": 1001, "activityId": 1, "skillId": 3380, "level": 5},
            {"typeId": 1001, "activityId": 1, "skillId": 3388, "level": 1},
            {"typeId": 1001, "activityId": 8, "skillId": 3402, "level": 1},
            {"typeId": 1002, "activityId": 1, "skillId": 0, "level": 3},
            {"typeId": 1002, "activityId": 1, "skillId": 3380, "level": 9}
          ],
          "products": [
            {"typeId": 1001, "activityId": 1},
            {"typeId": 1002, "activityId": 1}
          ]
        }"#,
    )
    .unwrap();
    assert_eq!(skills.required(1001, 1), [(3380, 5), (3388, 1)]);
    assert!(skills.required(1002, 1).is_empty(), "bad rows are dropped");
    assert!(skills.lists(1002, 1));
    assert!(!skills.lists(1003, 1), "an unknown blueprint is not 'none'");
    assert!(JobSkills::from_json("not json").is_err());

    // The bundled file: the demo product's blueprint needs Industry V.
    let bundled = JobSkills::bundled().expect("bundled industry data parses");
    assert_eq!(bundled.required(2813, 1), [(3380, 5)]);
    assert!(bundled.lists(681, 1) && bundled.required(681, 1).is_empty());

    // A pilot short of a required skill blocks the stage and names it.
    let mut state = live();
    state.slot_scheduler.left_out.insert(MARCUS);
    state.slot_scheduler.touch();
    state.sync_slot_scheduler(
        Some(&industry()),
        Some(&skills),
        &|_| "Industry".into(),
        NOW,
    );
    let report = state.slot_scheduler.report.clone().unwrap();
    assert_eq!(report.schedule.finish, None);
    assert_eq!(
        report.skill_names.get(&3380).map(String::as_str),
        Some("Industry")
    );
    // PART's blueprint is not in that list, so its check is flagged.
    assert_eq!(report.unlisted_skills, 1);
}
