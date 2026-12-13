use super::*;

#[path = "../../../tests/fixtures/impact.rs"]
mod fixtures;

fn fixture() -> (Catalogue, Catalogue, Vec<Plan>) {
    let pair = snapshot::read(&fixtures::pair().to_string()).unwrap();
    let before = pair.before.unwrap();
    let plans = snapshot::inputs(fixtures::files(), &before);
    (before, pair.after, plans)
}

#[test]
fn saved_plan_impact_same_build_targeted_matches_full_replay_and_repeat_is_silent() {
    let (before, after, plans) = fixture();
    let baseline = History::baseline(plans, &before);
    let changed = [
        Dependency::Effect(700),
        Dependency::Blueprint(901),
        Dependency::Type(587),
    ]
    .into();
    let targeted = baseline.compare(&after, Some(&changed));
    let full = baseline.compare(&after, None);
    assert_eq!(targeted.report.plans, full.report.plans);
    assert_eq!(targeted.report.rerun, 4);
    assert_eq!(full.report.rerun, 5);
    assert_eq!(targeted.report.plans[0].status, Status::Changed);
    assert_eq!(targeted.report.plans[1].status, Status::Changed);
    assert_eq!(targeted.report.plans[2].status, Status::Changed);
    assert_eq!(targeted.report.plans[3].status, Status::Unchanged);
    assert_eq!(targeted.report.plans[4].status, Status::Broken);
    assert!(targeted.report.plans[4]
        .reason
        .as_deref()
        .unwrap()
        .contains("Rifter"));
    assert_eq!(targeted.compare(&after, None).report, targeted.report);
    for fit in &targeted.report.plans[..2] {
        assert!(fit.values.iter().any(|v| v.before.as_deref() == Some("225")
            && v.after.as_deref() == Some("250")
            && v.unit == "m/s"));
    }
    assert!(targeted.report.plans[2]
        .values
        .iter()
        .any(|m| m.label.contains("Plate")
            && m.before.as_deref() == Some("12")
            && m.after.as_deref() == Some("30")));
}

fn batch(snapshot: serde_json::Value) -> Report {
    let (body, ok) =
        check_plans(Some(fixtures::files()), Some(snapshot.to_string()), true).unwrap();
    assert!(!ok);
    serde_json::from_str(&body).unwrap()
}

#[test]
fn saved_plan_impact_missing_or_incomplete_index_falls_back_to_full_replay() {
    let indexed = batch(fixtures::pair());
    assert_eq!(indexed.replay, Replay::Targeted);
    assert_eq!(indexed.rerun, 4);
    for changes in [
        serde_json::Value::Null,
        serde_json::json!(["types", "typeDogma", "blueprints"]),
    ] {
        let mut source = fixtures::pair();
        source["changes"] = changes;
        let compared = batch(source);
        assert_eq!(compared.replay, Replay::Full);
        assert_eq!(compared.rerun, 5);
        assert_eq!(compared.plans, indexed.plans);
    }
}

#[test]
fn saved_plan_impact_unavailable_tables_and_lost_intermediate_are_never_unchanged() {
    let mut partial = fixtures::pair();
    partial["tables"]
        .as_object_mut()
        .unwrap()
        .remove("blueprints");
    assert_eq!(batch(partial).plans[2].status, Status::Unverified);
    let mut lost = fixtures::pair();
    lost["tables"]["blueprints"]
        .as_array_mut()
        .unwrap()
        .remove(0);
    assert_eq!(batch(lost.clone()).plans[2].status, Status::Broken);
    let (before, _, plans) = fixture();
    let mut after = snapshot::read(&lost.to_string()).unwrap().after;
    let compared = History::baseline(plans, &before).compare(&after, None);
    after.revision = Revision::official("20261210T130000Z".into(), 42);
    assert_eq!(
        compared.compare(&after, None).report.plans[2].status,
        Status::Broken
    );
    let mut missing = fixtures::pair();
    missing["tables"]
        .as_object_mut()
        .unwrap()
        .remove("dogmaEffects");
    assert_eq!(batch(missing).plans[0].status, Status::Unverified);
}

#[test]
fn saved_plan_impact_bad_snapshot_and_invalid_recipe_fail_closed() {
    for private in ["{}", "[]", "{private", "{\"release\":\"../\"}"] {
        assert!(check_plans(Some(fixtures::files()), Some(private.into()), true).is_err());
    }
    let mut untrusted = fixtures::pair();
    untrusted["tables"]["blueprints"][0]["activities"]["manufacturing"]["materials"][0]
        ["quantity"] = serde_json::json!(-1);
    assert!(check_plans(Some(fixtures::files()), Some(untrusted.to_string()), true).is_err());
    let plans = vec![(
        "json".to_owned(),
        r#"{"product_type_id":802,"quantity":-1}"#.into(),
    )];
    let (body, valid) = check_plans(
        Some(plans),
        Some(fixtures::release(false).to_string()),
        true,
    )
    .unwrap();
    assert!(!valid && body.contains("Broken"));
}

#[test]
fn saved_plan_impact_bounds_compounded_effects_before_expansion() {
    let mut snapshot = fixtures::release(false);
    let modifiers = &mut snapshot["tables"]["dogmaEffects"][1]["modifierInfo"];
    let modifier = modifiers[0].clone();
    *modifiers = serde_json::Value::Array(vec![modifier; 512]);
    let input = vec![("dna".into(), "585:2046;64::".into())];
    let (body, valid) = check_plans(Some(input), Some(snapshot.to_string()), true).unwrap();
    assert!(!valid && body.contains("Unverified"));
}

#[test]
fn saved_plan_impact_incomplete_mirror_keeps_verified_baseline() {
    let (before, after, plans) = fixture();
    let history = History::baseline(plans, &before);
    let mut conn = crate::storage::db::open_in_memory().unwrap();
    conn.execute("INSERT INTO characters(character_id) VALUES(1)", [])
        .unwrap();
    conn.execute(
        "INSERT INTO saved_plan_impact(character_id,baseline,report) VALUES(1,?1,?2)",
        (
            serde_json::to_string(&history).unwrap(),
            history.report.json(),
        ),
    )
    .unwrap();
    let reference = crate::sde::reference::ReferenceData {
        universe: None,
        items: after.names,
        locations: Default::default(),
        skills: crate::names::Sde::load_bundled().unwrap(),
        fittings: after.fittings,
        dogma: after.dogma,
        industry: after.industry,
        planets: None,
    };
    let tx = conn.transaction().unwrap();
    publish(
        &tx,
        &Default::default(),
        &reference,
        None,
        43,
        "mirror",
        None,
    )
    .unwrap();
    tx.commit().unwrap();
    let summary = load_report(&conn, 1).unwrap().unwrap();
    assert!(summary.plans.iter().all(|p| p.status == Status::Unverified));
    let saved: String = conn
        .query_row(
            "SELECT baseline FROM saved_plan_impact WHERE character_id=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<History>(&saved).unwrap().report,
        history.report
    );
}

#[test]
fn saved_plan_impact_change_of_character_and_demo_clear_the_preview() {
    let mut state = crate::app::state::AppState::new(false);
    state.plan_impact = Some(batch(fixtures::pair()));
    state.active_character_id = Some(1);
    state.characters = vec![1, 2]
        .into_iter()
        .map(|character_id| crate::storage::repositories::CharacterRow {
            character_id,
            ..Default::default()
        })
        .collect();
    state.set_active_character(2);
    assert!(state.plan_impact.is_none());
    state.plan_impact = Some(batch(fixtures::pair()));
    crate::demo::data::seed_demo_state(&mut state);
    assert!(state.plan_impact.is_none());
}
