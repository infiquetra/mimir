//! Net-worth trace (#690): AccessKit labels, interaction and Linux pixel
//! snapshots for a complete comparison and a coverage-degraded one. The
//! panel renders from `AppState` alone: no shell, runtime, database or
//! network.

use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::app::state::AppState;
use mimir::app::wealth::{Action, Basis, Line, Owner, Snapshot};
use mimir::names::resolver::NameResolver;
use mimir::storage::repositories::CharacterRow;

const LYRA: i64 = 900000001;
const ORION: i64 = 900000002;
const KANA: i64 = 900000003;
const TRIT: i64 = 34;
const PYE: i64 = 35;
const JITA: i64 = 60003760;

fn owner(id: i64, balance_isk: i64, holdings: Basis, orders: Basis, escrow_isk: i64) -> Owner {
    Owner {
        character_id: id,
        cash: Basis::Included,
        holdings,
        orders,
        balance: balance_isk * 100,
        escrow: escrow_isk * 100,
        observed_at: Some(1),
        excluded_units: 0,
    }
}

fn held(owner: i64, type_id: i64, units: i64) -> Line {
    Line {
        owner,
        type_id,
        place: JITA,
        held: units,
        listed: 0,
    }
}

fn snapshot(
    id: i64,
    taken_at: i64,
    owners: Vec<Owner>,
    lines: Vec<Line>,
    prices: &[(i64, f64)],
) -> Snapshot {
    Snapshot {
        id,
        taken_at,
        hub: "Jita".into(),
        priced_at: Some(taken_at - 120),
        owners,
        lines,
        prices: prices.iter().copied().collect(),
    }
}

/// Two dated views. Lyra moves cash into a buy order and hands 10
/// Tritanium to Orion, Orion buys 2 Pyerite, and Tritanium's mark rises
/// by 2 ISK. Degraded: Orion's asset access is revoked and Kana joins.
fn fixture(degraded: bool) -> AppState {
    let mut state = AppState::new(true);
    state.characters = [
        (LYRA, "Lyra Vale"),
        (ORION, "Orion Shore"),
        (KANA, "Kana Snow"),
    ]
    .into_iter()
    .filter(|(id, _)| degraded || *id != KANA)
    .map(|(character_id, name)| CharacterRow {
        character_id,
        name: name.into(),
        ..Default::default()
    })
    .collect();
    state.active_character_id = Some(LYRA);
    let included = Basis::Included;
    let unseen = Basis::NotObserved;
    let before = snapshot(
        1,
        1_795_000_000,
        vec![
            owner(LYRA, 900, included, included, 0),
            owner(ORION, 500, included, unseen, 0),
        ],
        vec![held(LYRA, TRIT, 10), held(ORION, PYE, 4)],
        &[(TRIT, 10.0), (PYE, 20.0)],
    );
    let mut owners = vec![
        owner(LYRA, 850, included, included, 50),
        owner(
            ORION,
            460,
            if degraded { Basis::Denied } else { included },
            unseen,
            0,
        ),
    ];
    let mut lines = vec![held(ORION, TRIT, 10), held(ORION, PYE, 6)];
    if degraded {
        owners.push(owner(KANA, 300, included, unseen, 0));
        lines = vec![held(KANA, PYE, 3)];
    }
    let after = snapshot(
        2,
        1_795_086_400,
        owners,
        lines,
        &[(TRIT, 12.0), (PYE, 20.0)],
    );
    state.wealth.history = vec![before, after];
    state.wealth.loaded = true;
    state
}

fn resolver() -> NameResolver {
    let mut resolver = NameResolver::new();
    resolver.insert(TRIT, "Tritanium".into());
    resolver.insert(PYE, "Pyerite".into());
    resolver
}

fn panel(state: AppState, size: (f32, f32)) -> Harness<'static, AppState> {
    let names = resolver();
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, state| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    mimir::ui::wallet::show_wealth(ui, state, &names);
                });
            },
            state,
        )
}

fn expand(h: &mut Harness<'_, AppState>) {
    h.get_by_label("Trace details").click();
    h.run_steps(2);
}

fn has(h: &Harness<'_, AppState>, label: &str) -> bool {
    h.query_all_by_label(label).next().is_some()
}

fn assert_clean(h: &Harness<'_, AppState>, size: (f32, f32)) {
    h.check_accessibility();
    harness::check_paint_bounds(&h.output().shapes, size).unwrap();
    for text in harness::painter_texts(&h.output().shapes) {
        assert!(
            !harness::contains_raw_eve_id(&text),
            "raw identifier {text:?}"
        );
        for id in [LYRA, ORION, KANA, JITA] {
            assert!(!text.contains(&id.to_string()), "raw identifier {text:?}");
        }
    }
}

#[test]
fn wealth_reconciliation_complete_trace_labels_every_component() {
    for size in harness::VIEWPORTS {
        let mut h = panel(fixture(false), size);
        h.get_by_label("Net worth +20.00 ISK");
        assert!(
            h.query_by_label("Wallet cash").is_none(),
            "collapsed by default"
        );
        expand(&mut h);
        for label in [
            "Complete comparison",
            "Wallet cash",
            "Buy-order escrow",
            "Quantity changes",
            "Price movement",
            "Moved between pilots",
            "Coverage changes",
            "Unquoted remainder",
            "Total change",
            "-90.00 ISK",
            "+50.00 ISK",
            "+40.00 ISK",
            "+20.00 ISK",
            "Moved between your pilots · 10 units · 120.00 ISK at mark · net-neutral",
            "Tritanium",
            "Pyerite",
            "10 → 10",
            "4 → 6",
            "Not observed in either view · Orion Shore market orders",
            "Include Lyra Vale",
            "Forget wealth history for Orion Shore",
        ] {
            assert!(has(&h, label), "missing {label:?}");
        }
        assert!(h
            .query_by_label_contains(
                "Marks · lowest sell at Jita IV-4 · Caldari Navy Assembly Plant"
            )
            .is_some());
        assert!(h.query_by_label_contains("Coverage changed").is_none());
        assert!(h.query_by_label_contains("Not quoted").is_none());
        assert_clean(&h, size);
        assert!(
            h.state().wealth.action.is_none(),
            "rendering queues nothing"
        );
    }
}

#[test]
fn wealth_reconciliation_degraded_trace_isolates_coverage() {
    for size in harness::VIEWPORTS {
        let mut h = panel(fixture(true), size);
        expand(&mut h);
        for label in [
            "Coverage changed · 3 sources",
            "Orion Shore · Holdings · Included before · Access denied now",
            "Kana Snow · Wallet · Not in this view before · Included now",
            "Kana Snow · Holdings · Not in this view before · Included now",
            "Include Kana Snow",
        ] {
            assert!(has(&h, label), "missing {label:?}");
        }
        assert!(h.query_by_label("Complete comparison").is_none());
        assert_clean(&h, size);
    }
}

#[test]
fn wealth_reconciliation_actions_need_explicit_clicks_and_respect_offline() {
    let mut h = panel(fixture(false), harness::VIEWPORTS[0]);
    expand(&mut h);
    h.get_by_label("Capture snapshot").click();
    h.run_steps(2);
    assert_eq!(h.state_mut().wealth.action.take(), Some(Action::Capture));

    h.get_by_label("Forget wealth history for Orion Shore")
        .click();
    h.run_steps(2);
    assert!(
        h.state().wealth.action.is_none(),
        "one click only arms the purge"
    );
    h.get_by_label("Confirm forget for Orion Shore").click();
    h.run_steps(2);
    assert_eq!(
        h.state_mut().wealth.action.take(),
        Some(Action::Forget(ORION))
    );

    h.get_by_label("Include Orion Shore").click();
    h.run_steps(2);
    assert!(h.state().wealth.excluded.contains(&ORION));

    h.state_mut().offline = true;
    h.run_steps(2);
    h.get_by_label("Capture snapshot").click();
    h.run_steps(2);
    assert!(h.state().wealth.action.is_none(), "offline cannot capture");
    assert!(
        has(&h, "Wallet cash"),
        "saved views stay comparable offline"
    );
}

#[test]
fn wealth_reconciliation_single_snapshot_prompts_for_another() {
    let mut state = fixture(false);
    state.wealth.history.truncate(1);
    let mut h = panel(state, harness::VIEWPORTS[0]);
    h.get_by_label("Capture two snapshots to trace a change");
    expand(&mut h);
    assert!(h.query_by_label("Wallet cash").is_none());
    h.get_by_label("Clear wealth history");
}

#[test]
fn wealth_reconciliation_unpriced_transfer_reads_not_quoted() {
    const MORPHITE: i64 = 11399;
    let mut state = fixture(false);
    state.wealth.history[0].lines.push(held(LYRA, MORPHITE, 7));
    state.wealth.history[1].lines.push(held(ORION, MORPHITE, 7));
    let names = {
        let mut names = resolver();
        names.insert(MORPHITE, "Morphite".into());
        names
    };
    let size = harness::VIEWPORTS[0];
    let mut h = Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, state| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    mimir::ui::wallet::show_wealth(ui, state, &names);
                });
            },
            state,
        );
    expand(&mut h);
    h.get_by_label("Net worth +20.00 ISK");
    for label in [
        "Moved between your pilots · 10 units · 120.00 ISK at mark · net-neutral",
        "Moved between your pilots · 7 units · Not quoted · net-neutral",
        "Morphite",
        "7 → 7",
    ] {
        assert!(has(&h, label), "missing {label:?}");
    }
    assert_eq!(
        h.query_all_by_label("Not quoted").count(),
        3,
        "no value column shows zero for a type never quoted"
    );
    assert!(h.query_by_label_contains("17 units").is_none());
    assert_clean(&h, size);
}

#[test]
fn wealth_reconciliation_oldest_end_choice_keeps_the_comparison() {
    let mut state = fixture(false);
    let mut third = state.wealth.history[1].clone();
    third.id = 3;
    third.taken_at += 86_400;
    state.wealth.history.push(third);
    // A stale choice of the oldest view as the end of the comparison.
    state.wealth.after = Some(1);
    let mut h = panel(state, harness::VIEWPORTS[0]);
    expand(&mut h);
    for label in ["Compare from", "Compare to", "Wallet cash", "Total change"] {
        assert!(has(&h, label), "missing {label:?}");
    }
    assert_clean(&h, harness::VIEWPORTS[0]);
}

#[cfg(target_os = "linux")]
#[test]
fn wealth_reconciliation_complete_and_degraded_snapshots() {
    if !harness::adapter_available_or_skip("Wealth reconciliation snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, degraded) in [("complete", false), ("degraded", true)] {
        for size in harness::VIEWPORTS {
            let mut h = panel(fixture(degraded), size);
            expand(&mut h);
            h.snapshot_options(
                format!("card_690/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
