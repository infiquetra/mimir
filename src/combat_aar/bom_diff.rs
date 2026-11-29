//! Fit BOM diff tests (`combat_aar::bom_diff`): multiset
//! Changes vs Full replacement, hangar spares excluded
//! from the baseline, and the frozen `evidenceAtGeneration`
//! guarantee at the SQLite layer.

use std::collections::HashMap;

use super::matchup_and_bom::*;
use crate::storage::db;
use crate::storage::repositories;

fn item(type_id: i64, name: &str, group: InventoryGroup, quantity: i64) -> InventoryItem {
    InventoryItem {
        type_id,
        name: name.to_string(),
        group,
        quantity,
        charge_name: None,
        state_label: "Online".to_string(),
    }
}

fn fit(hull: i64, hull_name: &str, items: Vec<InventoryItem>) -> FitInventory {
    FitInventory {
        hull_type_id: hull,
        hull_name: hull_name.to_string(),
        fit_name: "Test Fit".to_string(),
        items,
        complete: true,
    }
}

fn required_map(diff: &BomDiff) -> HashMap<String, (i64, i64)> {
    diff.required
        .iter()
        .map(|line| (line.name.clone(), (line.required, line.shortfall)))
        .collect()
}

#[test]
fn changes_mode_counts_positive_deltas_only() {
    let baseline = fit(
        587,
        "Rifter",
        vec![
            item(2048, "Damage Control II", InventoryGroup::Low, 2),
            item(22291, "Ballistic Control System II", InventoryGroup::Low, 1),
        ],
    );
    let target = fit(
        587,
        "Rifter",
        vec![
            item(2048, "Damage Control II", InventoryGroup::Low, 3),
            item(4025, "Gyrostabilizer II", InventoryGroup::Low, 2),
        ],
    );
    let diff = bom_diff(&baseline, &target, BomMode::Changes, &HashMap::new());
    let required = required_map(&diff);
    assert_eq!(required.get("Damage Control II"), Some(&(1, 1)));
    assert_eq!(required.get("Gyrostabilizer II"), Some(&(2, 2)));
    assert!(!required.contains_key("Rifter"));
    assert_eq!(
        diff.removals,
        vec![("Ballistic Control System II".to_string(), 1)]
    );
    assert!(!diff.different_hulls);
    assert!(!diff.incomplete);
}

#[test]
fn full_replacement_counts_hull_and_every_item() {
    let baseline = fit(
        587,
        "Rifter",
        vec![item(2048, "Damage Control II", InventoryGroup::Low, 3)],
    );
    let target = fit(
        587,
        "Rifter",
        vec![item(2048, "Damage Control II", InventoryGroup::Low, 1)],
    );
    let diff = bom_diff(
        &baseline,
        &target,
        BomMode::FullReplacement,
        &HashMap::new(),
    );
    let required = required_map(&diff);
    assert_eq!(required.get("Rifter"), Some(&(1, 1)));
    assert_eq!(required.get("Damage Control II"), Some(&(1, 1)));
    assert!(diff.removals.is_empty());
}

#[test]
fn hangar_spares_never_shrink_the_baseline() {
    // Lost-fit shape: baseline is the destroyed fit, target
    // is the replacement. Spares may only cut shortfall;
    // required stays identical with or without them.
    let baseline = fit(
        587,
        "Rifter",
        vec![item(2048, "Damage Control II", InventoryGroup::Low, 1)],
    );
    let target = fit(
        587,
        "Rifter",
        vec![item(2048, "Damage Control II", InventoryGroup::Low, 3)],
    );
    let mut spares = HashMap::new();
    spares.insert(2048, 5);
    let with = bom_diff(&baseline, &target, BomMode::FullReplacement, &spares);
    let without = bom_diff(
        &baseline,
        &target,
        BomMode::FullReplacement,
        &HashMap::new(),
    );
    let (with_map, without_map) = (required_map(&with), required_map(&without));
    assert_eq!(with_map.get("Damage Control II"), Some(&(3, 0)));
    assert_eq!(without_map.get("Damage Control II"), Some(&(3, 3)));
    // Spares already covered by baseline equipment cannot
    // push a Changes requirement negative or invent stock.
    let changes = bom_diff(&target, &target, BomMode::Changes, &spares);
    assert!(changes.required.is_empty());
}

#[test]
fn cargo_to_slot_move_does_not_buy_a_second_module() {
    let baseline = fit(
        587,
        "Rifter",
        vec![item(2048, "Damage Control II", InventoryGroup::Cargo, 1)],
    );
    let target = fit(
        587,
        "Rifter",
        vec![item(2048, "Damage Control II", InventoryGroup::Low, 1)],
    );
    let diff = bom_diff(&baseline, &target, BomMode::Changes, &HashMap::new());
    assert!(diff.required.is_empty());
    assert!(diff.removals.is_empty());
}

#[test]
fn different_hulls_diff_without_slot_pairing() {
    let baseline = fit(
        587,
        "Rifter",
        vec![item(2048, "Damage Control II", InventoryGroup::Low, 1)],
    );
    let target = fit(
        24702,
        "Hurricane",
        vec![item(2048, "Damage Control II", InventoryGroup::Low, 1)],
    );
    let diff = bom_diff(&baseline, &target, BomMode::Changes, &HashMap::new());
    assert!(diff.different_hulls);
    let required = required_map(&diff);
    assert_eq!(required.get("Hurricane"), Some(&(1, 1)));
    assert!(!required.contains_key("Damage Control II"));
    assert_eq!(diff.removals, vec![("Rifter".to_string(), 1)]);
}

#[test]
fn configuration_change_is_visible_but_not_a_purchase() {
    let mut base_item = item(209, "Scourge Heavy Missile", InventoryGroup::Cargo, 100);
    base_item.charge_name = Some("Scourge Heavy Missile".to_string());
    let mut target_item = base_item.clone();
    target_item.charge_name = Some("Nova Heavy Missile".to_string());
    // Same fitted module, different loaded charge: model as
    // the launcher row carrying the charge identity.
    let mut launcher_base = item(1877, "Heavy Missile Launcher II", InventoryGroup::High, 1);
    launcher_base.charge_name = Some("Scourge Heavy Missile".to_string());
    let mut launcher_target = launcher_base.clone();
    launcher_target.charge_name = Some("Nova Heavy Missile".to_string());
    let baseline = fit(587, "Rifter", vec![launcher_base]);
    let target = fit(587, "Rifter", vec![launcher_target]);
    let diff = bom_diff(&baseline, &target, BomMode::Changes, &HashMap::new());
    assert!(diff.required.is_empty());
    assert_eq!(diff.config_changes.len(), 1);
    assert_eq!(diff.config_changes[0].name, "Heavy Missile Launcher II");
}

#[test]
fn incomplete_sources_qualify_the_diff() {
    let mut baseline = fit(587, "Rifter", vec![]);
    baseline.complete = false;
    let target = fit(
        587,
        "Rifter",
        vec![item(2048, "Damage Control II", InventoryGroup::Low, 1)],
    );
    let diff = bom_diff(&baseline, &target, BomMode::Changes, &HashMap::new());
    assert!(diff.incomplete);
}

#[test]
fn candidate_edits_never_mutate_frozen_evidence_json() {
    let conn = db::open_in_memory().expect("db opens");
    let evidence_v1 = "{\"score\":49,\"band\":\"Partial\",\"seed\":true}";
    let report_id = repositories::save_aar_report(
        &conn,
        90000001,
        "2026.11.28 10:00:00",
        evidence_v1,
        "{\"summary\":\"first\"}",
        100,
    )
    .expect("report saved");
    repositories::save_aar_candidate(
        &conn,
        report_id,
        "candidate-0",
        "{\"name\":\"Draft A\"}",
        101,
    )
    .expect("candidate saved");
    // Edit the candidate, then re-save the report with new
    // prose AND a different evidence payload: the stored
    // evidence must remain byte-identical to v1.
    repositories::save_aar_candidate(
        &conn,
        report_id,
        "candidate-0",
        "{\"name\":\"Draft B\",\"edited\":true}",
        102,
    )
    .expect("candidate edited");
    let again = repositories::save_aar_report(
        &conn,
        90000001,
        "2026.11.28 10:00:00",
        "{\"score\":100,\"tampered\":true}",
        "{\"summary\":\"second\"}",
        103,
    )
    .expect("report re-saved");
    assert_eq!(again, report_id);
    let stored = repositories::get_aar_report(&conn, 90000001, "2026.11.28 10:00:00")
        .expect("report loads")
        .expect("report exists");
    assert_eq!(stored.evidence_at_generation, evidence_v1);
    assert_eq!(
        stored.evidence_at_generation.as_bytes(),
        evidence_v1.as_bytes()
    );
    assert_eq!(stored.report_json, "{\"summary\":\"second\"}");
    let candidates = repositories::list_aar_candidates(&conn, report_id).expect("candidates list");
    assert_eq!(
        candidates,
        vec![(
            "candidate-0".to_string(),
            "{\"name\":\"Draft B\",\"edited\":true}".to_string()
        )]
    );
}

#[test]
fn quantity_only_change_has_no_config_change() {
    // #641 repair (P3-1): adding a second identical copy
    // cancels matching occurrences first — a quantity
    // line, never a spurious "configuration differs".
    let baseline = fit(
        587,
        "Rifter",
        vec![item(2048, "Damage Control II", InventoryGroup::Low, 1)],
    );
    let target = fit(
        587,
        "Rifter",
        vec![
            item(2048, "Damage Control II", InventoryGroup::Low, 1),
            item(2048, "Damage Control II", InventoryGroup::Low, 1),
        ],
    );
    let diff = bom_diff(&baseline, &target, BomMode::Changes, &HashMap::new());
    assert_eq!(required_map(&diff).get("Damage Control II"), Some(&(1, 1)));
    assert!(
        diff.config_changes.is_empty(),
        "quantity-only change reported config changes: {:?}",
        diff.config_changes
    );
    // Removal side is symmetric.
    let reverse = bom_diff(&target, &baseline, BomMode::Changes, &HashMap::new());
    assert!(reverse.config_changes.is_empty());
    assert_eq!(reverse.removals, vec![("Damage Control II".to_string(), 1)]);
}

#[test]
fn inventory_to_eft_round_trips_through_real_parser() {
    // #641 repair (P2-5): the AI baseline EFT is real
    // EFT, proven by the shipped parser against the
    // bundled catalogue.
    let inventory = fit(
        587,
        "Rifter",
        vec![
            item(2048, "Damage Control II", InventoryGroup::Low, 1),
            item(12076, "1MN Afterburner II", InventoryGroup::Medium, 1),
            item(2929, "200mm AutoCannon II", InventoryGroup::High, 1),
        ],
    );
    let eft = inventory.to_eft();
    assert!(eft.starts_with("[Rifter, Test Fit]\n"), "{eft}");
    let types = crate::names::fitting_types::FittingTypes::load_bundled().expect("catalogue");
    match crate::fitting::dna::parse_import(&eft, &types) {
        crate::fitting::eft::EftImportOutcome::Imported(parsed) => {
            assert_eq!(parsed.ship_name, "Rifter");
            assert!(
                parsed.report.issues.is_empty(),
                "{:?}",
                parsed.report.issues
            );
            let names: Vec<&str> = parsed.items.iter().map(|item| item.name.as_str()).collect();
            assert!(names.contains(&"Damage Control II"), "{names:?}");
            assert!(names.contains(&"200mm AutoCannon II"), "{names:?}");
        }
        other => panic!("round trip must import: {other:?}"),
    }
}

#[test]
fn generation_replace_freezes_matching_pair_and_prunes_candidates() {
    // #641 repair (P2-4): one generation commits
    // atomically — evidence and report always describe
    // the same run, stale candidates are pruned, and a
    // failed generation rolls back whole.
    let conn = db::open_in_memory().expect("db opens");
    let gen1 = repositories::save_aar_report_with_candidates(
        &conn,
        90000001,
        "fight|3|100|20|9",
        "{\"evidenceSummary\":\"run one\"}",
        "{\"summary\":\"first\"}",
        &[
            ("candidate-0".to_string(), "{\"name\":\"A\"}".to_string()),
            ("candidate-1".to_string(), "{\"name\":\"B\"}".to_string()),
        ],
        100,
    )
    .expect("generation one saved");
    // A comparison edit after generation cannot reach
    // the frozen evidence.
    repositories::save_aar_candidate(&conn, gen1, "candidate-0", "{\"name\":\"A edited\"}", 101)
        .expect("candidate edited");
    let stored = repositories::get_aar_report(&conn, 90000001, "fight|3|100|20|9")
        .expect("load")
        .expect("exists");
    assert_eq!(
        stored.evidence_at_generation,
        "{\"evidenceSummary\":\"run one\"}"
    );
    assert_eq!(stored.report_json, "{\"summary\":\"first\"}");

    // Second generation: evidence + report replace
    // TOGETHER, stale candidate-1 is pruned.
    let gen2 = repositories::save_aar_report_with_candidates(
        &conn,
        90000001,
        "fight|3|100|20|9",
        "{\"evidenceSummary\":\"run two\"}",
        "{\"summary\":\"second\"}",
        &[("candidate-0".to_string(), "{\"name\":\"C\"}".to_string())],
        102,
    )
    .expect("generation two saved");
    assert_eq!(gen2, gen1);
    let stored = repositories::get_aar_report(&conn, 90000001, "fight|3|100|20|9")
        .expect("load")
        .expect("exists");
    assert_eq!(
        stored.evidence_at_generation,
        "{\"evidenceSummary\":\"run two\"}"
    );
    assert_eq!(stored.report_json, "{\"summary\":\"second\"}");
    assert_eq!(
        repositories::list_aar_candidates(&conn, gen1).expect("list"),
        vec![("candidate-0".to_string(), "{\"name\":\"C\"}".to_string())]
    );

    // Duplicate candidate keys fail the whole
    // transaction: prior generation stays byte-identical.
    let failed = repositories::save_aar_report_with_candidates(
        &conn,
        90000001,
        "fight|3|100|20|9",
        "{\"evidenceSummary\":\"run three\"}",
        "{\"summary\":\"third\"}",
        &[
            ("candidate-0".to_string(), "{\"name\":\"D\"}".to_string()),
            ("candidate-0".to_string(), "{\"name\":\"E\"}".to_string()),
        ],
        103,
    );
    assert!(failed.is_err(), "duplicate keys must roll back: {failed:?}");
    let stored = repositories::get_aar_report(&conn, 90000001, "fight|3|100|20|9")
        .expect("load")
        .expect("exists");
    assert_eq!(
        stored.evidence_at_generation,
        "{\"evidenceSummary\":\"run two\"}"
    );
    assert_eq!(stored.report_json, "{\"summary\":\"second\"}");
    assert_eq!(
        repositories::list_aar_candidates(&conn, gen1).expect("list"),
        vec![("candidate-0".to_string(), "{\"name\":\"C\"}".to_string())]
    );
}
