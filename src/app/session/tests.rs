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
    let pilot = serde_json::from_value(serde_json::json!({
        "enabled":["Colony"],"namespace":"fictional","grant":1,
        "entries":{
            "visit:80:stall": entry("Visit", now + 5 * 60),
            "pin:80:3": entry("Colony", now + 20 * 60)
        }
    }))
    .unwrap();
    app.deadlines.pilots.insert(VALE, pilot);
    let choose = |app: &AppState| assess(app, &app.session, &types, &sde, &dogma).next;
    app.session.goal.extractor = 4;
    assert_eq!(
        choose(&app),
        Some(Step::ReviewExtractor(VALE, now + 5 * 60))
    );
    // With 6 minutes of review the visit is no longer reachable,
    // so the extractor expiry behind it is the next urgent step.
    app.session.goal.extractor = 6;
    assert_eq!(
        choose(&app),
        Some(Step::ReviewExtractor(VALE, now + 20 * 60))
    );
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
