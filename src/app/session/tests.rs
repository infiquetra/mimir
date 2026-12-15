use super::*;
use crate::fitting::dogma_catalogue::shared_bundled_dogma;

fn fixture() -> (AppState, Sde, std::sync::Arc<DogmaCatalogue>, FittingTypes) {
    let types = FittingTypes::load_bundled().unwrap();
    let sde = Sde::load_bundled().unwrap();
    let dogma = shared_bundled_dogma().unwrap();
    let app = example(&types, &sde, &dogma).unwrap();
    (app, sde, dogma, types)
}

// Answer key at noon UTC. Vale needs a queued level at 14:00, then
// 12 minutes. Sol has the hull here and the module elsewhere. No move
// was promised. One station ask costs 65 ISK, below the 100 ISK cap.
#[test]
fn session_next_step_offline_paste_and_twenty_minute_answer_key() {
    let (app, sde, dogma, types) = fixture();
    let plan = &app.session;
    let report = assess(&app, plan, &types, &sde, &dogma);
    assert_eq!(report.next, Some(Step::Prepare(SOL)));
    assert_eq!(report.pilots[&VALE].basis.training, Some(7200));
    let sol = &report.pilots[&SOL];
    assert_eq!(sol.minutes, Some(12));
    assert_eq!(sol.basis.missing, Some([(2048, 1)].into()));
    assert_eq!(sol.basis.cost, Some(65.0));
    assert!(plan.goal.parts.contains_key(&587));
    assert!(report.skills.gaps.is_empty());
    assert!(!report.skills.entries.is_empty());
    assert!(plan.action.is_none());
}

#[test]
fn session_next_step_paused_and_missing_market_page_prevent_a_winner() {
    let (mut app, sde, dogma, types) = fixture();
    app.session
        .queues
        .get_mut(&VALE)
        .unwrap()
        .data
        .queue
        .as_mut()
        .unwrap()[0]
        .finish_date = None;
    app.session
        .quotes
        .as_mut()
        .unwrap()
        .books
        .get_mut(&2048)
        .unwrap()
        .expected = 2;
    let report = assess(&app, &app.session, &types, &sde, &dogma);
    assert_eq!(report.next, None);
    assert!(report.pilots[&VALE]
        .reasons
        .iter()
        .any(|s| s.contains("paused")));
    assert_eq!(report.pilots[&SOL].basis.cost, None);
    assert!(report.pilots[&SOL]
        .reasons
        .iter()
        .any(|s| s.contains("market page")));
}

#[test]
fn session_next_step_only_achievable_subscribed_extractor_can_take_priority() {
    let (mut app, sde, dogma, types) = fixture();
    let at = app.now_utc().timestamp() + 5 * 60;
    let pilot = serde_json::from_value(serde_json::json!({
        "enabled":["Colony"],"namespace":"fictional","grant":1,
        "entries":{"test":{"kind":"Colony","at":at,"observed":null,"phase":"Pending",
            "cancelled":false,"sequence":0,"attempt":0}}
    }))
    .unwrap();
    app.deadlines.pilots.insert(VALE, pilot);
    let choose = |app: &AppState| assess(app, &app.session, &types, &sde, &dogma).next;
    app.session.goal.extractor = 4;
    assert_eq!(choose(&app), Some(Step::ReviewExtractor(VALE, at)));
    app.session.goal.fit_first = true;
    assert_eq!(choose(&app), Some(Step::Prepare(SOL)));
    app.session.goal.fit_first = false;
    app.session.goal.extractor = 6;
    assert_eq!(choose(&app), Some(Step::Prepare(SOL)));
    app.session.goal.extractor = 4;
    app.session.goal.pilots.get_mut(&VALE).unwrap().deferred = true;
    assert_eq!(choose(&app), Some(Step::Prepare(SOL)));
    app.session.goal.pilots.get_mut(&VALE).unwrap().deferred = false;
    app.deadlines.forget(VALE);
    assert_eq!(choose(&app), Some(Step::Prepare(SOL)));
}

#[test]
fn colony_intervention_session_planner_treats_a_colony_visit_as_urgent() {
    let (mut app, sde, dogma, types) = fixture();
    let now = app.now_utc().timestamp();
    let entry = |kind: &str, at: i64| {
        serde_json::json!({"kind":kind,"at":at,"observed":now,"phase":"Pending",
            "cancelled":false,"sequence":0,"attempt":0})
    };
    // A forecast colony visit in 5 minutes and an extractor expiry
    // in 20: both ride on the colony subscription, and the planner
    // picks the earlier one that still leaves the review time.
    let mut visit = entry("Visit", now + 5 * 60);
    visit["cause"] = "Overflow".into();
    let pilot = serde_json::from_value(serde_json::json!({
        "enabled":["Colony"],"namespace":"fictional","grant":1,
        "entries":{
            "visit:80:stall": visit,
            "pin:80:3": entry("Colony", now + 20 * 60)
        }
    }))
    .unwrap();
    app.deadlines.pilots.insert(VALE, pilot);
    let choose = |app: &AppState| assess(app, &app.session, &types, &sde, &dogma).next;
    let cause =
        |app: &AppState| assess(app, &app.session, &types, &sde, &dogma).pilots[&VALE].cause;
    app.session.goal.extractor = 4;
    assert_eq!(
        choose(&app),
        Some(Step::ReviewExtractor(VALE, now + 5 * 60))
    );
    // The planner keeps what the visit is for.
    assert_eq!(cause(&app), Some(Cause::Overflow));
    // With 6 minutes of review the visit is no longer reachable,
    // so the extractor expiry behind it is the next urgent step.
    app.session.goal.extractor = 6;
    assert_eq!(
        choose(&app),
        Some(Step::ReviewExtractor(VALE, now + 20 * 60))
    );
    assert_eq!(cause(&app), Some(Cause::Expiry));
    // A withdrawn visit is ignored.
    app.session.goal.extractor = 4;
    app.deadlines
        .pilots
        .get_mut(&VALE)
        .unwrap()
        .entries
        .get_mut("visit:80:stall")
        .unwrap()
        .cancelled = true;
    assert_eq!(
        choose(&app),
        Some(Step::ReviewExtractor(VALE, now + 20 * 60))
    );
}

/// Load one colony for Vale the way the shell does and run the
/// real reminder pass over it. `extractors` are expiry offsets in
/// seconds from now; the factory line stalls after `cycles` hours.
fn vale_colony(app: &mut AppState, cycles: i64, extractors: &[i64]) -> i64 {
    use crate::app::deadlines::Action;
    use crate::app::state::{LoadState, PlanetSelection, PlanetaryData, SelectedColonyDetail};
    use crate::esi::models::{
        ExtractorDetails, PinContent, PlanetColony, PlanetColonyDetail, PlanetLink, PlanetPin,
        PlanetRoute,
    };
    let now = app.now_utc().timestamp();
    let stamp = |at: i64| {
        chrono::DateTime::from_timestamp(at, 0)
            .unwrap()
            .to_rfc3339()
    };
    let route = |from: i64, to: i64, commodity: i64| PlanetRoute {
        source_pin_id: from,
        destination_pin_id: to,
        content_type_id: commodity,
        ..Default::default()
    };
    let link = |a: i64, b: i64| PlanetLink {
        source_pin_id: a,
        destination_pin_id: b,
        link_level: 0,
    };
    // A launchpad feeding the bundled Ukomi Superconductor
    // schematic: ten of each input per hourly cycle.
    let mut detail = PlanetColonyDetail {
        pins: vec![
            PlanetPin {
                pin_id: 1,
                type_id: 2256,
                contents: [3691, 9838]
                    .map(|type_id| PinContent {
                        type_id,
                        amount: cycles * 10,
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
        links: vec![link(1, 2)],
        routes: vec![route(1, 2, 3691), route(1, 2, 9838), route(2, 1, 17136)],
    };
    for (pin_id, expiry) in (3..).zip(extractors) {
        detail.pins.push(PlanetPin {
            pin_id,
            type_id: 3068,
            install_time: stamp(now - 3600),
            expiry_time: Some(stamp(now + expiry)),
            extractor_details: Some(ExtractorDetails {
                product_type_id: Some(2268),
                qty_per_cycle: Some(100),
                cycle_time: Some(3600),
            }),
            ..Default::default()
        });
        detail.links.push(link(1, pin_id));
        detail.routes.push(route(pin_id, 1, 2268));
    }
    let selection = PlanetSelection {
        character_id: VALE,
        planet_id: 80,
    };
    app.active_character_id = Some(VALE);
    app.planetary_selected_planet_id = Some(80);
    app.planetary = LoadState::Ready(PlanetaryData {
        colonies: Ok(vec![PlanetColony {
            planet_id: 80,
            last_update: stamp(now),
            num_pins: detail.pins.len() as i64,
            ..Default::default()
        }]),
        detail: Some(SelectedColonyDetail {
            selection,
            result: Ok(detail),
        }),
    });
    let schematics = crate::names::planet_schematics::PlanetSchematicsRef::load_bundled().unwrap();
    app.colony_forecast.observed(selection, true, now);
    app.colony_forecast
        .sync(&app.planetary, Some(VALE), Some(80), Some(&schematics), now);
    app.deadlines.pilots.remove(&VALE);
    app.deadlines.action = Some(Action::Toggle(VALE, Kind::Colony, true));
    app.update_deadlines(None, true, &egui::Context::default());
    now
}

#[test]
fn colony_intervention_factory_only_visit_reaches_the_session_planner() {
    let (mut app, sde, dogma, types) = fixture();
    // No extractor on the colony: its only reminder is the visit
    // for the factory that runs dry in one hour.
    let now = vale_colony(&mut app, 1, &[]);
    let pilot = &app.deadlines.pilots[&VALE];
    let live: Vec<_> = pilot.entries.values().filter(|e| !e.cancelled).collect();
    assert_eq!(live.len(), 1);
    assert_eq!((live[0].kind, live[0].at), (Kind::Visit, now + 3600));
    assert_eq!(live[0].cause, Some(Cause::Starvation));
    // A visit is a known deadline for the colony subscription, so
    // the pilot is not set aside as having none.
    assert!(pilot.problems.is_empty(), "{:?}", pilot.problems);

    app.session.goal.budget = 120;
    app.session.goal.extractor = 4;
    let report = assess(&app, &app.session, &types, &sde, &dogma);
    assert_eq!(report.pilots[&VALE].extractor, Some(now + 3600));
    assert_eq!(report.pilots[&VALE].cause, Some(Cause::Starvation));
    assert_eq!(report.next, Some(Step::ReviewExtractor(VALE, now + 3600)));
}

#[test]
fn colony_intervention_planets_reminders_and_session_share_one_coalesced_visit() {
    use crate::app::colony_forecast::StallKind;
    let (mut app, sde, dogma, types) = fixture();
    // The factory runs dry in three hours and two extractors expire
    // in five and six: three warnings, one trip.
    let now = vale_colony(&mut app, 3, &[5 * 3600, 6 * 3600]);
    let entry = app
        .colony_forecast
        .current(Some(VALE), Some(80))
        .expect("forecast");
    assert!(
        entry.forecast.issues.is_empty(),
        "{:?}",
        entry.forecast.issues
    );
    assert_eq!(entry.forecast.warnings.len(), 3);

    // Planets: one visit, three due.
    let visits = entry.visits(now, 24).expect("dated");
    assert_eq!(visits.len(), 1);
    assert_eq!(
        (visits[0].at(), visits[0].due, visits[0].cause),
        (now + 3 * 3600, 3, StallKind::InputStarvation)
    );
    let headline = crate::ui::planets::forecast::visit_line(entry, now, 24, 14);
    assert_eq!(
        headline,
        format!(
            "Visit by {} \u{00b7} 3 due within 24 h \u{00b7} 0 later",
            crate::ui::planets::forecast::clock(now + 3 * 3600)
        )
    );

    // Reminders: that same visit and nothing else. The two expiries
    // it covers are not reminders of their own.
    let pilot = &app.deadlines.pilots[&VALE];
    let live: Vec<_> = pilot
        .entries
        .iter()
        .filter(|(_, e)| !e.cancelled)
        .map(|(key, e)| (key.as_str(), e.kind, e.at, e.cause))
        .collect();
    let key = format!("visit:80:{}", now + 3 * 3600);
    assert_eq!(
        live,
        vec![(
            key.as_str(),
            Kind::Visit,
            now + 3 * 3600,
            Some(Cause::Starvation)
        )]
    );

    // Session: the same time and the same cause.
    app.session.goal.budget = 480;
    app.session.goal.extractor = 4;
    let report = assess(&app, &app.session, &types, &sde, &dogma);
    assert_eq!(report.pilots[&VALE].extractor, Some(now + 3 * 3600));
    assert_eq!(report.pilots[&VALE].cause, Some(Cause::Starvation));
    assert_eq!(
        report.next,
        Some(Step::ReviewExtractor(VALE, now + 3 * 3600))
    );

    // A shorter interval splits the trip the same way everywhere:
    // the starvation, then the two expiries together.
    app.colony_forecast.visit_interval_hours = 1;
    app.update_deadlines(None, true, &egui::Context::default());
    // (the reminder pass is throttled; an action forces it)
    app.deadlines.action = Some(crate::app::deadlines::Action::Toggle(
        VALE,
        Kind::Colony,
        true,
    ));
    app.update_deadlines(None, true, &egui::Context::default());
    let entry = app
        .colony_forecast
        .current(Some(VALE), Some(80))
        .expect("forecast");
    let visits = entry.visits(now, 1).expect("dated");
    assert_eq!(
        visits.iter().map(|v| (v.at(), v.due)).collect::<Vec<_>>(),
        vec![
            (now + 3 * 3600, 1),
            (now + 5 * 3600, 1),
            (now + 6 * 3600, 1)
        ]
    );
    let live: Vec<_> = app.deadlines.pilots[&VALE]
        .entries
        .values()
        .filter(|e| !e.cancelled)
        .map(|e| (e.kind, e.at, e.cause))
        .collect();
    assert_eq!(
        live,
        vec![
            (Kind::Visit, now + 3 * 3600, Some(Cause::Starvation)),
            (Kind::Visit, now + 5 * 3600, Some(Cause::Expiry)),
            (Kind::Visit, now + 6 * 3600, Some(Cause::Expiry)),
        ]
    );
}

#[test]
fn session_next_step_unknown_travel_and_overspending_never_pass() {
    let (mut app, sde, dogma, types) = fixture();
    app.session.goal.ceiling = Some(64);
    let check = |app: &AppState| assess(app, &app.session, &types, &sde, &dogma);
    assert!(check(&app).next.is_none());
    app.session.goal.ceiling = None;
    app.session.goal.pilots.get_mut(&SOL).unwrap().origin = None;
    assert!(check(&app).next.is_none());
    app.session.goal.pilots.get_mut(&SOL).unwrap().origin = Some(HUBS[1].destination.station);
    assert!(check(&app).next.is_none());
    app.session.goal.per_gate = 2;
    app.session.goal.budget = 1440;
    let result = check(&app);
    let row = &result.pilots[&SOL];
    let hops = row.basis.gates.unwrap();
    assert!(hops > 0);
    assert_eq!(row.minutes, Some(12 + 2 * hops));
    assert!(row.route_source.is_some());
}

#[test]
fn session_next_step_invalid_paste_clears_old_answer_and_preserves_startup() {
    let (mut app, sde, dogma, types) = fixture();
    let startup = app.startup_view;
    for bad in ["[Rifter, Test]\nUnknown Part".to_owned(), "x".repeat(65537)] {
        app.session.paste = bad;
        assert!(app.session.import(&types).is_err());
        assert!(assess(&app, &app.session, &types, &sde, &dogma)
            .next
            .is_none());
        assert!(app.session.goal.parts.is_empty());
    }
    app.session.paste = "587:2048;1::".into();
    app.session.import(&types).unwrap();
    assert_eq!(app.session.goal.parts, [(587, 1), (2048, 1)].into());
    assert_eq!(app.startup_view, startup);
}

#[test]
fn session_next_step_lost_access_drops_the_saved_recipe_and_prior_evidence() {
    let (mut app, sde, dogma, types) = fixture();
    let report = assess(&app, &app.session, &types, &sde, &dogma);
    let p = &mut app.session;
    p.saved.push(SavedGoal {
        id: 3,
        prior: report.checkpoint(&p.goal),
        claim: Some((SOL, 1)),
    });
    p.current = Some(3);
    p.action = Some(Action::Save { reserve: false });
    p.detail = report.next;
    p.revoke(SOL);
    p.reopen(3);
    assert!(p.saved.is_empty() && p.action.is_none() && p.current.is_none());
    assert!(p.goal.pilots.is_empty() && p.goal.parts.is_empty());
    assert!(p.detail.is_none() && p.quotes.is_none() && p.queues.is_empty());
}

#[test]
fn session_next_step_switch_removal_or_demo_exit_discards_comparison() {
    for transition in 0..3 {
        let (mut app, _, _, _) = fixture();
        app.active_character_id = Some(VALE);
        app.session.action = Some(Action::Save { reserve: true });
        app.session.detail = Some(Step::Prepare(SOL));
        app.session.paste = "private".into();
        match transition {
            0 => app.set_active_character(SOL),
            1 => app.remove_character(SOL),
            _ => app.clear_for_demo_exit(),
        }
        assert!(app.session.action.is_none() && app.session.detail.is_none());
        assert!(app.session.goal.parts.is_empty() && app.session.paste.is_empty());
        assert!(app.session.quotes.is_none() && app.session.queues.is_empty());
    }
}
