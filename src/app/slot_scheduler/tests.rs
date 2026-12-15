//! How honest the order schedule is about its evidence (#693).
//! Every test here is one of the `production_deadline` cases.

use super::*;
use crate::app::state::{BlueprintsData, IndustryJobsData, SectionError, SkillsData};
use crate::esi::models::Skill;
use crate::industry_dag::slot_scheduler::Block;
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
/// one ORE and takes an hour. No job needs a skill.
fn industry() -> IndustryRef {
    catalogue(3_600, r#""skills": [],"#)
}

/// The same recipes with another PART job time and skill section.
fn catalogue(part_secs: i64, skills: &str) -> IndustryRef {
    IndustryRef::from_json(&format!(
        r#"{{
          {skills}
          "activities": [
            {{"typeId": 1001, "activityId": 1, "time": 3600}},
            {{"typeId": 1004, "activityId": 1, "time": {part_secs}}}
          ],
          "materials": [
            {{"typeId": 1001, "activityId": 1, "materialTypeId": 3004, "quantity": 2}},
            {{"typeId": 1001, "activityId": 1, "materialTypeId": 34, "quantity": 10}},
            {{"typeId": 1004, "activityId": 1, "materialTypeId": 34, "quantity": 1}}
          ],
          "products": [
            {{"typeId": 1001, "activityId": 1, "productTypeId": 3001, "quantity": 1}},
            {{"typeId": 1004, "activityId": 1, "productTypeId": 3004, "quantity": 1}}
          ]
        }}"#
    ))
    .expect("fixture parses")
}

/// The station the order is built in: the basket's default hub.
fn station() -> i64 {
    AppState::new(false).basket.hub.destination.station
}

/// An original in the hangar of the station the order is built in.
fn original(item_id: i64, type_id: i64) -> CharacterBlueprint {
    CharacterBlueprint {
        item_id,
        type_id,
        location_id: station(),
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
/// holds both blueprints; every list and skill sheet was read now,
/// and the facility is stated to have no time bonus.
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
        state
            .coverage
            .records
            .extend([read(pilot, Source::Jobs, NOW)]);
    }
    state.industry_chain_selected_type_id = Some(HULL);
    state.industry_chain_quantity = "2".into();
    let scheduler = &mut state.slot_scheduler;
    scheduler.open = true;
    scheduler.time_bonus_percent = "0".into();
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
    state.sync_slot_scheduler(Some(&industry()), &|_| "Industry".into(), NOW);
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
    assert_eq!(
        report.doubts,
        [
            Doubt::StaleBlueprints { pilot: MARCUS },
            Doubt::StaleJobs { pilot: MARCUS }
        ]
    );
    assert_eq!(report.status(), Status::Unverified);
    assert!(report.schedule.finish.is_some(), "the plan is still shown");

    // Blueprints alone read over an hour ago, jobs current.
    let mut state = live();
    state.slot_scheduler.note_industry(
        MARCUS,
        &lists(Vec::new(), vec![original(503, PART_BLUEPRINT)]),
        NOW,
        old,
    );
    let report = solve_now(&mut state);
    assert_eq!(report.doubts, [Doubt::StaleBlueprints { pilot: MARCUS }]);
    assert_eq!(report.status(), Status::Unverified);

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
    let live = live_jobs(ARIA, &jobs, station());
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
    // The most the game gives: a Sotiyo with a Tech II rig in null.
    assert_eq!(parse_bonus("65.28"), Some(MAX_TIME_BONUS));
    // Blank is not zero, and nothing above the game's range passes.
    for bad in [
        "", " ", "-1", "65.29", "70", "99.9", "100", "NaN", "inf", "ten",
    ] {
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
    // Waiting buys 24 ORE; buying four PART buys 20 ORE and the
    // parts. With ore to spare at 5 each that is 500 against 120.
    state.basket.snapshot = Some(std::sync::Arc::new(Snapshot {
        destination,
        books: [book(PART, 100.0, 10), book(ORE, 5.0, 1_000)].into(),
    }));
    let report = solve_now(&mut state);
    assert_eq!(
        report.schedule.alternatives[0].bought,
        [(ORE, 20), (PART, 4)]
    );
    assert_eq!(report.schedule.alternatives[0].waited, [(ORE, 24)]);
    assert_eq!(report.extra_isk, [Some(380.0)]);

    // Only 20 ore are asked at 5; the next four cost 50 each.
    // Waiting needs all 24: 100 + 200. Buying needs 20 and 400 of
    // parts. The difference is 200, not the 380 that pricing "four
    // ore" at the cheapest asks would give: the other 20 use those.
    let tiered = |ore_at_fifty: i64| {
        let (kind, mut ore) = book(ORE, 5.0, 20);
        if ore_at_fifty > 0 {
            let mut dear = ore.orders[0].clone();
            dear.price = 50.0;
            dear.volume_remain = ore_at_fifty;
            ore.orders.push(dear);
        }
        Some(std::sync::Arc::new(Snapshot {
            destination,
            books: [book(PART, 100.0, 10), (kind, ore)].into(),
        }))
    };
    state.basket.snapshot = tiered(4);
    assert_eq!(solve_now(&mut state).extra_isk, [Some(200.0)]);
    // With only the 20 on the book the waiting plan cannot be
    // filled, so there is no comparison to quote.
    state.basket.snapshot = tiered(0);
    assert_eq!(solve_now(&mut state).extra_isk, [None]);
    state.basket.snapshot = tiered(3);
    assert_eq!(solve_now(&mut state).extra_isk, [None]);
    state.basket.snapshot = Some(std::sync::Arc::new(Snapshot {
        destination,
        books: [book(PART, 100.0, 10), book(ORE, 5.0, 1_000)].into(),
    }));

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
fn production_deadline_schedule_is_rebuilt_whenever_the_clock_or_an_input_moves() {
    let mut state = live();
    let industry = industry();
    let name = |_: i64| "Industry".to_owned();
    assert!(state.sync_slot_scheduler(Some(&industry), &name, NOW));
    let first = state.slot_scheduler.report.clone().unwrap();
    // Same second, same inputs: nothing is gathered or solved.
    assert!(!state.sync_slot_scheduler(Some(&industry), &name, NOW));
    assert!(std::sync::Arc::ptr_eq(
        &first,
        state.slot_scheduler.report.as_ref().unwrap()
    ));
    // Every later second starts from that second, never an earlier
    // rounded one, so identical inputs give the schedule shifted.
    assert!(state.sync_slot_scheduler(Some(&industry), &name, NOW + 30));
    let later = state.slot_scheduler.report.clone().unwrap();
    assert_eq!(later.now, NOW + 30);
    assert_eq!(
        later.schedule.finish,
        first.schedule.finish.map(|at| at + 30)
    );
    // The order changing is seen without a touch.
    state.industry_chain_quantity = "3".into();
    assert!(state.sync_slot_scheduler(Some(&industry), &name, NOW + 30));
    // Closing the panel drops the report; nothing runs while closed.
    state.slot_scheduler.open = false;
    assert!(state.sync_slot_scheduler(Some(&industry), &name, NOW + 60));
    assert!(state.slot_scheduler.report.is_none());
    assert!(!state.sync_slot_scheduler(Some(&industry), &name, NOW + 120));
    // No order, no report.
    state.slot_scheduler.open = true;
    state.industry_chain_selected_type_id = None;
    assert!(!state.sync_slot_scheduler(Some(&industry), &name, NOW + 120));
    assert!(state.slot_scheduler.report.is_none());
    // No industry data, no report.
    state.industry_chain_selected_type_id = Some(HULL);
    assert!(!state.sync_slot_scheduler(None, &name, NOW + 120));
    assert!(state.slot_scheduler.report.is_none());
}

#[test]
fn production_deadline_the_exact_second_decides_the_verdict() {
    // One PART on Aria's original is a one-hour job. At 12:00:59
    // it ends at 13:00:59, so a 13:00:00 deadline is missed by 59
    // seconds. Starting from the rounded minute called it on time.
    let mut state = live();
    state.slot_scheduler.left_out.insert(MARCUS);
    state.slot_scheduler.add_line(PART, 1);
    state.slot_scheduler.deadline = "2026-11-30 13:00".into();
    let name = |_: i64| "Industry".to_owned();
    state.sync_slot_scheduler(Some(&industry()), &name, NOW + 59);
    let report = state.slot_scheduler.report.clone().unwrap();
    assert_eq!(report.now, NOW + 59);
    assert_eq!(report.schedule.jobs[0].start, NOW + 59);
    assert_eq!(report.schedule.finish, Some(NOW + 3_600 + 59));
    assert_eq!(report.status(), Status::Late { by: 59 });
    // On the minute it is met exactly.
    state.sync_slot_scheduler(Some(&industry()), &name, NOW + 60);
    assert_eq!(
        state.slot_scheduler.report.as_ref().unwrap().status(),
        Status::Late { by: 60 }
    );
    let mut state = live();
    state.slot_scheduler.left_out.insert(MARCUS);
    state.slot_scheduler.add_line(PART, 1);
    state.slot_scheduler.deadline = "2026-11-30 13:00".into();
    assert_eq!(solve_now(&mut state).status(), Status::OnTime { spare: 0 });
}

#[test]
fn production_deadline_an_expired_quote_or_replaced_catalogue_is_never_answered_from_before() {
    use crate::esi::endpoints::basket::Book;
    use crate::esi::models::RegionalOrder;
    use crate::industry_dag::make_vs_buy::basket::Snapshot;

    let mut state = live();
    let name = |_: i64| "Industry".to_owned();
    let destination = state.basket.hub.destination;
    let book = |type_id: i64, price: f64, expires_at: i64| {
        (
            type_id,
            Book {
                orders: vec![RegionalOrder {
                    type_id,
                    location_id: destination.station,
                    is_buy_order: false,
                    price,
                    volume_remain: 1_000,
                    min_volume: 1,
                    ..Default::default()
                }],
                observed_at: NOW - 60,
                expires_at,
                pages: 1,
                expected: 1,
                issue: None,
            },
        )
    };
    // The ore quote runs out 30 seconds from now.
    state.basket.snapshot = Some(std::sync::Arc::new(Snapshot {
        destination,
        books: [book(PART, 100.0, NOW + 600), book(ORE, 5.0, NOW + 30)].into(),
    }));
    let first = industry();
    assert!(state.sync_slot_scheduler(Some(&first), &name, NOW));
    let report = state.slot_scheduler.report.clone().unwrap();
    assert_eq!(report.extra_isk, [Some(380.0)]);
    // Still inside the same minute, the quote is one second from
    // its end and still priced.
    assert!(state.sync_slot_scheduler(Some(&first), &name, NOW + 29));
    assert_eq!(
        state.slot_scheduler.report.as_ref().unwrap().extra_isk,
        [Some(380.0)]
    );
    // At its expiry the same snapshot prices nothing. No option
    // was touched and under a minute has passed.
    assert!(state.sync_slot_scheduler(Some(&first), &name, NOW + 30));
    assert_eq!(
        state.slot_scheduler.report.as_ref().unwrap().extra_isk,
        [None]
    );

    // A catalogue update lands in the same second: PART now takes
    // two hours a run. Nothing else changed, and the release name
    // did not either.
    let mut state = live();
    assert!(state.sync_slot_scheduler(Some(&first), &name, NOW));
    assert_eq!(
        state
            .slot_scheduler
            .report
            .as_ref()
            .unwrap()
            .schedule
            .finish,
        Some(NOW + 4 * 3_600)
    );
    let replaced = catalogue(7_200, r#""skills": [],"#);
    assert_ne!(first.fingerprint(), replaced.fingerprint());
    assert!(state.sync_slot_scheduler(Some(&replaced), &name, NOW));
    assert_eq!(
        state
            .slot_scheduler
            .report
            .as_ref()
            .unwrap()
            .schedule
            .finish,
        Some(NOW + 6 * 3_600)
    );
    // And again 20 seconds later, back to a catalogue whose recipe
    // for PART was removed: blocked, not the earlier finish.
    let removed = IndustryRef::from_json(
        r#"{"skills": [],
            "activities": [{"typeId": 1001, "activityId": 1, "time": 3600}],
            "materials": [
              {"typeId": 1001, "activityId": 1, "materialTypeId": 34, "quantity": 10}],
            "products": [
              {"typeId": 1001, "activityId": 1, "productTypeId": 3001, "quantity": 1}]}"#,
    )
    .unwrap();
    state.slot_scheduler.add_line(PART, 4);
    assert!(state.sync_slot_scheduler(Some(&first), &name, NOW + 10));
    assert!(matches!(
        state.slot_scheduler.report.as_ref().unwrap().status(),
        Status::OnTime { .. }
    ));
    assert!(state.sync_slot_scheduler(Some(&removed), &name, NOW + 20));
    let report = state.slot_scheduler.report.clone().unwrap();
    assert_eq!(report.status(), Status::Blocked);
    assert_eq!(report.schedule.finish, None);
    assert!(report.schedule.jobs.is_empty());
    assert!(report.schedule.purchases.is_empty());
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
fn production_deadline_job_skill_requirements_come_from_the_catalogue_in_use() {
    let name = |_: i64| "Industry".to_owned();
    // The catalogue in use says HULL needs Industry 5. A pilot
    // short of it blocks the stage, and the skill is named.
    let gated = catalogue(
        3_600,
        r#""skills": [{"typeId": 1001, "activityId": 1, "skillId": 3380, "level": 5}],"#,
    );
    let mut state = live();
    state.slot_scheduler.left_out.insert(MARCUS);
    state.sync_slot_scheduler(Some(&gated), &name, NOW);
    let report = state.slot_scheduler.report.clone().unwrap();
    assert_eq!(report.schedule.finish, None);
    assert_eq!(report.status(), Status::Blocked);
    assert_eq!(
        report.schedule.blocked[0].reason,
        Block::SkillShort {
            pilot: ARIA,
            skill: 3380,
            need: 5,
            have: 0
        }
    );
    assert_eq!(
        report.skill_names.get(&3380).map(String::as_str),
        Some("Industry")
    );
    // With the skill trained the same catalogue schedules it.
    state.skills = LoadState::Ready(SkillsData {
        skills: skills(&[(3380, 5)]),
        queue: Vec::new(),
    });
    state.sync_slot_scheduler(Some(&gated), &name, NOW);
    assert!(matches!(
        state.slot_scheduler.report.as_ref().unwrap().status(),
        Status::OnTime { .. }
    ));

    // A catalogue that cannot state what its jobs need blocks every
    // stage. It is never On time on the guess that nothing is needed.
    let silent = catalogue(3_600, "");
    let mut state = live();
    state.sync_slot_scheduler(Some(&silent), &name, NOW);
    let report = state.slot_scheduler.report.clone().unwrap();
    assert_eq!(report.status(), Status::Blocked);
    assert_eq!(report.schedule.finish, None);
    assert!(report.schedule.jobs.is_empty());
    assert!(report
        .schedule
        .blocked
        .iter()
        .any(|stage| stage.reason == Block::SkillsUnknown));
}

#[test]
fn production_deadline_job_access_removed_or_expired_never_gives_a_verdict() {
    let on_time = |state: &mut AppState| matches!(solve_now(state).status(), Status::OnTime { .. });
    assert!(on_time(&mut live()));

    // Marcus's job access is revoked or its scope withdrawn. His
    // rows were read minutes ago, so an age check alone would pass
    // them. They are dropped and he is left out by name.
    for status in [Read::Revoked, Read::MissingScope] {
        let mut state = live();
        state
            .coverage
            .records
            .get_mut(&(MARCUS, Source::Jobs))
            .unwrap()
            .status = status;
        let report = solve_now(&mut state);
        let row = report.pilots.iter().find(|row| row.id == MARCUS).unwrap();
        assert_eq!(row.gap, Some(Gap::Jobs), "{status:?}");
        assert!(report.schedule.jobs.iter().all(|job| job.pilot == ARIA));
        assert_eq!(report.schedule.finish, Some(NOW + 6 * 3_600));
        // The rows do not come back when the record later recovers
        // without a new read of the list.
        state
            .coverage
            .records
            .extend([read(MARCUS, Source::Jobs, NOW)]);
        let report = solve_now(&mut state);
        let row = report.pilots.iter().find(|row| row.id == MARCUS).unwrap();
        assert_eq!(row.gap, Some(Gap::Jobs), "{status:?}");
        // A new read of the list brings him back.
        assert!(state.slot_scheduler.wants_jobs(MARCUS, NOW));
        assert!(state.slot_scheduler.note_jobs(MARCUS, Vec::new(), NOW));
        assert!(on_time(&mut state), "{status:?}");
    }
    // The active pilot is treated the same way.
    let mut state = live();
    state
        .coverage
        .records
        .get_mut(&(ARIA, Source::Jobs))
        .unwrap()
        .status = Read::Revoked;
    let report = solve_now(&mut state);
    assert_eq!(report.status(), Status::Blocked);
    assert_eq!(report.schedule.finish, None);

    // A record that failed, went stale, is partial, is waiting to
    // retry, has expired, or is missing keeps the plan on screen
    // but never as a verdict.
    type Spoil = fn(&mut Record);
    let spoils: [Spoil; 6] = [
        |record| record.status = Read::Failed,
        |record| record.status = Read::Stale,
        |record| record.status = Read::Partial,
        |record| {
            record.status = Read::WaitingToRetry;
            record.retry_at = Some(NOW + 60);
        },
        |record| record.expires_at = Some(NOW),
        |record| record.expires_at = None,
    ];
    for (at, spoil) in spoils.into_iter().enumerate() {
        let mut state = live();
        spoil(
            state
                .coverage
                .records
                .get_mut(&(MARCUS, Source::Jobs))
                .unwrap(),
        );
        let report = solve_now(&mut state);
        assert_eq!(
            report.doubts,
            [Doubt::StaleJobs { pilot: MARCUS }],
            "case {at}"
        );
        assert_eq!(report.status(), Status::Unverified, "case {at}");
        assert!(report.schedule.finish.is_some(), "case {at}");
    }
    let mut state = live();
    state.coverage.records.remove(&(MARCUS, Source::Jobs));
    assert_eq!(solve_now(&mut state).status(), Status::Unverified);

    // The record is current but vouches for a later read than the
    // rows held here: they are not the list it describes.
    let mut state = live();
    state
        .coverage
        .records
        .extend([read(MARCUS, Source::Jobs, NOW - 120)]);
    let report = solve_now(&mut state);
    assert_eq!(report.doubts, [Doubt::StaleJobs { pilot: MARCUS }]);
    assert_eq!(report.status(), Status::Unverified);
    // The saved read is asked for once, not on every pass.
    assert!(state.slot_scheduler.wants_jobs(MARCUS, NOW - 120));
    assert!(!state.slot_scheduler.wants_jobs(MARCUS, NOW - 120));
    // A pilot whose blueprints were never read has no rows to replace.
    assert!(!state.slot_scheduler.wants_jobs(99, NOW));
    assert!(!state.slot_scheduler.note_jobs(99, Vec::new(), NOW));
    // Taking that read's rows restores the verdict.
    assert!(state
        .slot_scheduler
        .note_jobs(MARCUS, Vec::new(), NOW - 120));
    assert!(!state.slot_scheduler.wants_jobs(MARCUS, NOW - 120));
    assert!(on_time(&mut state));
}

#[test]
fn production_deadline_facility_bonus_and_locations_are_never_assumed() {
    // No facility bonus entered: nothing is scheduled on a guess of
    // zero, and the answer is Blocked, not On time.
    for blank in ["", "  ", "abc", "80"] {
        let mut state = live();
        state.slot_scheduler.time_bonus_percent = blank.into();
        let report = solve_now(&mut state);
        assert_eq!(report.status(), Status::Blocked, "{blank:?}");
        assert_eq!(report.schedule.finish, None, "{blank:?}");
        assert!(report.schedule.jobs.is_empty(), "{blank:?}");
        assert!(report
            .schedule
            .blocked
            .iter()
            .all(|stage| matches!(stage.reason, Block::Facility | Block::Upstream { .. })));
    }
    assert_eq!(SlotScheduler::default().time_bonus_percent, "");
    // A stated bonus shortens every job: 50% halves the four hours.
    let mut state = live();
    state.slot_scheduler.time_bonus_percent = "50".into();
    assert_eq!(solve_now(&mut state).schedule.finish, Some(NOW + 2 * 3_600));

    // Marcus's PART original is in another station. It is left out,
    // so Aria's one original does all four runs: six hours, not four.
    let away = |state: &mut AppState, location_id: i64| {
        state.slot_scheduler.note_industry(
            MARCUS,
            &lists(
                Vec::new(),
                vec![CharacterBlueprint {
                    location_id,
                    ..original(503, PART_BLUEPRINT)
                }],
            ),
            NOW,
            NOW,
        );
    };
    let mut state = live();
    away(&mut state, 60_000_004);
    let report = solve_now(&mut state);
    assert_eq!(report.schedule.elsewhere, 1);
    assert!(report.schedule.jobs.iter().all(|job| job.pilot == ARIA));
    assert_eq!(report.schedule.finish, Some(NOW + 6 * 3_600));
    assert!(matches!(report.status(), Status::OnTime { .. }));
    // The explicit what-if counts it as moved, says so, and is
    // never a plain verdict.
    state.slot_scheduler.assume_transfer = true;
    let report = solve_now(&mut state);
    assert_eq!(report.schedule.finish, Some(NOW + 4 * 3_600));
    assert_eq!(report.doubts, [Doubt::AssumedTransfer { items: 1 }]);
    assert_eq!(report.status(), Status::Unverified);
    // With everything at the station the option assumes nothing.
    let mut state = live();
    state.slot_scheduler.assume_transfer = true;
    let report = solve_now(&mut state);
    assert!(report.doubts.is_empty());
    assert!(matches!(report.status(), Status::OnTime { .. }));

    // A blueprint in a container is at the station only when the
    // asset read places that container there.
    let mut state = live();
    away(&mut state, 777);
    assert_eq!(solve_now(&mut state).schedule.elsewhere, 1);
    let boxed = |owner: i64, location_id: i64| crate::pantry::indexer::PantryItem {
        character_id: owner,
        item_id: 777,
        type_id: 17_366,
        location_id,
        location_flag: "Hangar".into(),
        location_type: "station".into(),
        quantity: 1,
        is_singleton: true,
        is_blueprint_copy: false,
        is_blueprint: false,
    };
    let mut pantry = crate::pantry::PantrySnapshot {
        items: vec![boxed(MARCUS, station())],
        ..Default::default()
    };
    state.pantry = LoadState::Ready(pantry.clone());
    let report = solve_now(&mut state);
    assert_eq!(report.schedule.elsewhere, 0);
    assert_eq!(report.schedule.finish, Some(NOW + 4 * 3_600));
    // The same container in another station, or another pilot's
    // container with the same id, does not place it.
    for item in [boxed(MARCUS, 60_000_004), boxed(ARIA, station())] {
        pantry.items = vec![item];
        state.pantry = LoadState::Ready(pantry.clone());
        assert_eq!(solve_now(&mut state).schedule.elsewhere, 1);
    }

    // A job running in another facility delivers there. Its output
    // is not stock at this station.
    let job = |facility: i64| IndustryJob {
        activity_id: 1,
        blueprint_id: 900,
        blueprint_type_id: PART_BLUEPRINT,
        product_type_id: Some(PART),
        facility_id: facility,
        location_id: facility,
        output_location_id: facility,
        runs: 4,
        status: "active".into(),
        end_date: "2026-11-30T12:30:00Z".into(),
        ..Default::default()
    };
    let with_job = |facility: i64| {
        let mut state = live_state_with_job(job(facility));
        state.slot_scheduler.left_out.insert(MARCUS);
        stocked(&mut state, ARIA, 0, NOW);
        state.slot_scheduler.use_stock = true;
        state
    };
    let report = solve_now(&mut with_job(60_000_004));
    assert_eq!(report.stock, StockUse::Used);
    assert_eq!(report.schedule.output_elsewhere, 1);
    assert!(report.schedule.from_running.is_empty());
    let report = solve_now(&mut with_job(station()));
    assert_eq!(report.schedule.output_elsewhere, 0);
    assert_eq!(report.schedule.from_running.get(&PART), Some(&4));
}

#[test]
fn production_deadline_delivered_output_and_passed_blueprints_are_counted_once() {
    // Aria's four PART were delivered an hour ago and are in her
    // stock, read ten minutes ago. Her job list is older and still
    // shows the job. Marcus's stock was read before the job ended.
    let mut state = live_state_with_job(IndustryJob {
        activity_id: 1,
        blueprint_id: 900,
        blueprint_type_id: PART_BLUEPRINT,
        product_type_id: Some(PART),
        facility_id: station(),
        runs: 4,
        status: "active".into(),
        end_date: "2026-11-30T11:00:00Z".into(),
        ..Default::default()
    });
    let jobs_at = NOW - 1_800;
    state.slot_scheduler.note_jobs(
        ARIA,
        state.slot_scheduler.seen[&ARIA].jobs.clone().unwrap(),
        jobs_at,
    );
    state
        .coverage
        .records
        .extend([read(ARIA, Source::Jobs, jobs_at)]);
    stocked(&mut state, ARIA, 4, NOW - 600);
    stocked(&mut state, MARCUS, 0, NOW - 7_200);
    state.slot_scheduler.use_stock = true;
    let report = solve_now(&mut state);
    assert!(report.doubts.is_empty(), "{:?}", report.doubts);
    assert_eq!(report.stock, StockUse::Used);
    // Against Marcus's older read the job would look undelivered
    // and its four PART would be added to the four in stock.
    assert_eq!(report.schedule.output_withheld, 1);
    assert!(report.schedule.from_running.is_empty());
    assert_eq!(report.schedule.from_stock.get(&PART), Some(&4));
    assert_eq!(report.schedule.finish, Some(NOW + 2 * 3_600));

    // Marcus's original 503 also appears in Aria's older list: it
    // changed hands between the two reads. It is one blueprint.
    let mut state = live();
    state.slot_scheduler.note_industry(
        ARIA,
        &lists(
            Vec::new(),
            vec![original(501, HULL_BLUEPRINT), original(503, PART_BLUEPRINT)],
        ),
        NOW,
        NOW - 60,
    );
    let report = solve_now(&mut state);
    assert_eq!(report.schedule.relisted, 1);
    let parts: Vec<_> = report
        .schedule
        .jobs
        .iter()
        .filter(|job| job.product == PART)
        .collect();
    assert_eq!(parts.len(), 1);
    assert_eq!((parts[0].pilot, parts[0].runs), (MARCUS, 4));
    // Four runs on the one original, then two HULL: six hours.
    assert_eq!(report.schedule.finish, Some(NOW + 6 * 3_600));

    // Leaving Marcus out does not hand the blueprint back to Aria:
    // her list is the older read, and the item is no longer hers.
    state.slot_scheduler.left_out.insert(MARCUS);
    let report = solve_now(&mut state);
    assert_eq!(report.schedule.relisted, 1);
    assert!(report.schedule.jobs.is_empty());
    assert_eq!(report.schedule.finish, None);
    assert_eq!(report.status(), Status::Blocked);
    assert!(report
        .schedule
        .blocked
        .iter()
        .any(|stage| stage.product == PART && stage.reason == Block::NoBlueprint));
}

#[test]
fn production_deadline_another_pilots_saved_job_list_follows_its_coverage_record() {
    use crate::storage::coverage::{payload, save};
    let db = crate::storage::db::open_in_memory().expect("in-memory database");
    let load = |id: i64| -> Option<Vec<IndustryJob>> {
        let body = payload(&db, id, Source::Jobs).ok()??;
        serde_json::from_str(&body).ok()
    };
    // Marcus's job list was refreshed in the background two minutes
    // after the rows held here were read. He now has a job running
    // in his only slot until 14:00.
    let later = NOW + 120;
    let (key, record) = read(MARCUS, Source::Jobs, later);
    let running = vec![IndustryJob {
        job_id: 41,
        activity_id: 1,
        blueprint_id: 900,
        blueprint_type_id: 9_000,
        runs: 1,
        status: "active".into(),
        end_date: "2026-11-30T14:00:00Z".into(),
        ..Default::default()
    }];
    let body = serde_json::to_string(&running).unwrap();
    crate::storage::repositories::upsert_character(
        &db,
        &CharacterRow {
            character_id: MARCUS,
            name: "Marcus Hale".into(),
            ..Default::default()
        },
    )
    .expect("pilot row saves");
    save(&db, &record, Some(&body)).expect("coverage row saves");

    let mut state = live();
    state.coverage.clock = Some(later);
    state.coverage.records.insert(key, record);
    let name = |_: i64| "Industry".to_owned();
    // Before the saved rows are taken the record and the rows held
    // here are different reads: no verdict.
    state.sync_slot_scheduler(Some(&industry()), &name, later);
    let report = state.slot_scheduler.report.clone().unwrap();
    assert_eq!(report.doubts, [Doubt::StaleJobs { pilot: MARCUS }]);
    let marcus = report.pilots.iter().find(|row| row.id == MARCUS).unwrap();
    assert_eq!(marcus.slots[0], (1, 1), "the old rows show a free slot");

    // Taking them: Marcus's slot is busy, and the verdict returns.
    assert_eq!(state.refresh_scheduled_jobs(&load), 1);
    assert_eq!(
        state.refresh_scheduled_jobs(&load),
        0,
        "asked once per read"
    );
    state.sync_slot_scheduler(Some(&industry()), &name, later);
    let report = state.slot_scheduler.report.clone().unwrap();
    assert!(report.doubts.is_empty(), "{:?}", report.doubts);
    let marcus = report.pilots.iter().find(|row| row.id == MARCUS).unwrap();
    assert_eq!(marcus.slots[0], (0, 1));
    // His slot frees at 14:00, so he builds one PART while Aria
    // builds three: parts are done three hours after the read, and
    // Aria's two HULL take two more.
    assert_eq!(report.schedule.finish, Some(later + 5 * 3_600));
    let his: Vec<_> = report
        .schedule
        .jobs
        .iter()
        .filter(|job| job.pilot == MARCUS)
        .collect();
    assert_eq!(his.len(), 1);
    assert_eq!(his[0].start, NOW + 2 * 3_600);

    // The active pilot's rows come from the Industry view, never the
    // store; the demo and a closed panel never read it at all.
    let counted = std::cell::Cell::new(0);
    let counting = |id: i64| {
        counted.set(counted.get() + 1);
        load(id)
    };
    let mut state = live();
    state
        .coverage
        .records
        .extend([read(ARIA, Source::Jobs, later)]);
    state
        .coverage
        .records
        .extend([read(MARCUS, Source::Jobs, later)]);
    state.slot_scheduler.open = false;
    assert_eq!(state.refresh_scheduled_jobs(&counting), 0);
    state.slot_scheduler.open = true;
    state.demo = true;
    assert_eq!(state.refresh_scheduled_jobs(&counting), 0);
    assert_eq!(counted.get(), 0);
    state.demo = false;
    assert_eq!(state.refresh_scheduled_jobs(&counting), 1);
    assert_eq!(counted.get(), 1, "only the other pilot is read");

    // A saved list that cannot be loaded leaves the pilot unverified
    // and is not asked for again on the next pass.
    let mut state = live();
    state.coverage.clock = Some(later);
    state
        .coverage
        .records
        .extend([read(MARCUS, Source::Jobs, later)]);
    let missing = |_: i64| {
        counted.set(counted.get() + 1);
        None
    };
    assert_eq!(state.refresh_scheduled_jobs(&missing), 0);
    assert_eq!(state.refresh_scheduled_jobs(&missing), 0);
    assert_eq!(counted.get(), 2);
    state.sync_slot_scheduler(Some(&industry()), &name, later);
    assert_eq!(
        state.slot_scheduler.report.as_ref().unwrap().status(),
        Status::Unverified
    );
}
