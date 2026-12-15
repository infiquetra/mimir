//! Activity returns and LP cash-out (#701): AccessKit labels, interaction
//! and Linux pixel snapshots for a multi-session activity comparison with a
//! ship loss, an open run, unpriced loot and Catalyst crits, and for an LP
//! cash-out depth table where a liquid offer outranks a thin-book trap.
//! Both cards render from `AppState` alone: no shell, runtime, database or
//! network.

use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::app::activity_returns::lp::Origin;
use mimir::app::activity_returns::{
    Action, Activity, EventKey, Kind, Ledger, Line, Observed, Run, Source, Unreadable,
};
use mimir::app::state::{AppState, LoadState, WalletData};
use mimir::esi::endpoints::basket::Book;
use mimir::esi::endpoints::demo_loyalty;
use mimir::esi::models::LoyaltyPointItem;
use mimir::industry_dag::make_vs_buy::basket::Snapshot;
use mimir::mining::ledger::CyclePart;
use mimir::names::resolver::NameResolver;
use mimir::storage::repositories::CharacterRow;
use std::sync::Arc;

const LYRA: i64 = 900000001;
const LEAGUE: i64 = 1000166;
const VELDSPAR: i64 = 1230;
const RAILGUN: i64 = 2048;
/// 2026-11-28 12:00 UTC, the demo clock.
const NOON: i64 = 1_795_867_200;
const MIN: i64 = 60;
const HOUR: i64 = 3_600;
const ISK: i64 = 100;

fn run(id: i64, activity: Activity, start: i64, length: Option<i64>, prep: i64) -> Run {
    Run {
        id,
        pilot: LYRA,
        activity,
        started_at: start,
        ended_at: length.map(|l| start + l),
        prep_secs: prep,
        travel_secs: 0,
        note: String::new(),
    }
}

fn cash(id: i64, run: i64, kind: Kind, isk: i64) -> Line {
    Line {
        id,
        run,
        pilot: LYRA,
        kind,
        part: None,
        event: None,
        at: NOON - 20 * HOUR,
        cents: isk * ISK,
        type_id: 0,
        name: String::new(),
        units: 0,
        estimate: None,
        estimated_at: None,
    }
}

fn goods(id: i64, run: i64, kind: Kind, type_id: i64, units: i64, each: Option<i64>) -> Line {
    Line {
        kind,
        type_id,
        units,
        estimate: each.map(|e| e * ISK),
        estimated_at: each.map(|_| NOON - 20 * HOUR),
        ..cash(id, run, kind, 0)
    }
}

/// Lyra's runs. Abyssal: a 30-minute run kept 10M ISK with 5M of unsold
/// loot, a 25-minute run (5 of them prep) lost the ship, and one is still
/// running. Mining: an hour with a crit spike and residue, 4,000 units sold
/// for 60,000 ISK, and two hours with an unpriced drop. Exploration: four
/// one-hour runs, enough for quartiles.
fn comparison() -> AppState {
    let mut state = AppState::new(true);
    state.characters = vec![CharacterRow {
        character_id: LYRA,
        name: "Lyra Vale".into(),
        ..Default::default()
    }];
    state.active_character_id = Some(LYRA);
    let day = NOON - 24 * HOUR;
    let mut ledger = Ledger {
        runs: vec![
            run(1, Activity::Abyssal, day, Some(30 * MIN), 0),
            run(2, Activity::Abyssal, day + HOUR, Some(20 * MIN), 5 * MIN),
            run(3, Activity::Abyssal, NOON - 30 * MIN, None, 0),
            run(4, Activity::Mining, day + 2 * HOUR, Some(HOUR), 0),
            run(5, Activity::Mining, day + 4 * HOUR, Some(2 * HOUR), 0),
        ],
        lines: vec![
            cash(1, 1, Kind::Income, 12_000_000),
            cash(2, 1, Kind::Spent, 2_000_000),
            goods(3, 1, Kind::Loot, RAILGUN, 5, Some(1_000_000)),
            cash(4, 2, Kind::Income, 9_000_000),
            cash(5, 2, Kind::Spent, 1_500_000),
            cash(6, 2, Kind::HullLoss, 40_000_000),
            cash(7, 3, Kind::Income, 3_000_000),
            Line {
                part: Some(CyclePart::Base),
                ..goods(8, 4, Kind::Loot, VELDSPAR, 10_000, Some(15))
            },
            Line {
                part: Some(CyclePart::Critical),
                ..goods(9, 4, Kind::Loot, VELDSPAR, 2_000, Some(15))
            },
            Line {
                part: Some(CyclePart::Residue),
                ..goods(10, 4, Kind::Residue, VELDSPAR, 500, None)
            },
            Line {
                cents: 60_000 * ISK,
                ..goods(11, 4, Kind::Sale, VELDSPAR, 4_000, None)
            },
            Line {
                name: "Mordunium".into(),
                part: Some(CyclePart::Base),
                ..goods(12, 5, Kind::Loot, 0, 3_000, None)
            },
        ],
    };
    for (i, isk) in [5_000_000, 8_000_000, 12_000_000, 20_000_000]
        .into_iter()
        .enumerate()
    {
        let id = 6 + i as i64;
        ledger.runs.push(run(
            id,
            Activity::Exploration,
            day + (8 + i as i64) * HOUR,
            Some(HOUR),
            0,
        ));
        ledger.lines.push(cash(20 + id, id, Kind::Income, isk));
    }
    state.activity.adopt(ledger);
    state
}

/// Lyra holds 15,250 LP with the league. Every bundled offer is chosen at
/// ten redemptions against the bundled Jita orders, read at noon.
fn cash_out() -> AppState {
    let mut state = comparison();
    state.wallet = LoadState::Ready(WalletData {
        loyalty: vec![LoyaltyPointItem {
            corporation_id: LEAGUE,
            loyalty_points: 15_250,
        }],
        ..Default::default()
    });
    let bundle = demo_loyalty(NOON);
    let store = bundle.stores.into_iter().next().unwrap();
    let types: Vec<i64> = [636, 34, 22119, 1225, 2048, 2456, 16679].into();
    let books = types
        .into_iter()
        .filter(|kind| *kind != 16679)
        .map(|kind| {
            (
                kind,
                Book {
                    orders: bundle
                        .orders
                        .iter()
                        .filter(|o| o.type_id == kind)
                        .cloned()
                        .collect(),
                    observed_at: NOON,
                    expires_at: NOON + 300,
                    pages: 1,
                    expected: 1,
                    issue: None,
                },
            )
        })
        .collect();
    let lp = &mut state.activity.lp;
    lp.corporation = Some(LEAGUE);
    lp.chosen = store.offers.iter().map(|o| o.offer_id).collect();
    lp.store = Some(Arc::new(store));
    lp.origin = Some(Origin::Demo);
    lp.snapshot = Some(Arc::new(Snapshot {
        destination: lp.hub.destination,
        books,
    }));
    state
}

fn resolver() -> NameResolver {
    let mut resolver = NameResolver::new();
    for (id, name) in [
        (LEAGUE, "Demo Defense League"),
        (VELDSPAR, "Veldspar"),
        (RAILGUN, "Demo Small Railgun"),
        (34, "Tritanium"),
        (636, "Demo Light Missile"),
        (1225, "Demo Small Shield Booster"),
        (2456, "Demo Light Drone"),
        (22119, "Demo Memory Implant"),
        (16679, "Ferrogel"),
    ] {
        resolver.insert(id, name.into());
    }
    resolver
}

fn panel(state: AppState, size: (f32, f32), lp: bool) -> Harness<'static, AppState> {
    let names = resolver();
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, state| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if lp {
                        mimir::ui::wallet::show_lp_cash_out(ui, state, &names);
                    } else {
                        mimir::ui::wallet::show_activity_returns(ui, state, &names);
                    }
                });
            },
            state,
        )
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
        for id in [LYRA, LEAGUE, VELDSPAR, RAILGUN, 22119, 16679, 60003760] {
            assert!(!text.contains(&id.to_string()), "raw identifier {text:?}");
        }
    }
}

/// Open the card, the Mining figures and the crit-spike run.
fn open_mining(h: &mut Harness<'_, AppState>) {
    h.get_by_label("Activity details").click();
    h.run_steps(2);
    h.get_by_label("Mining runs").click();
    h.run_steps(2);
    h.get_by_label_contains("Mining · 2026-11-27 14:00 UTC")
        .click();
    h.run_steps(2);
}

#[test]
fn activity_returns_comparison_labels_every_figure_and_its_runs() {
    for size in harness::VIEWPORTS {
        let mut h = panel(comparison(), size, false);
        h.get_by_label("Realized +25,560,000.00 ISK");
        assert!(
            h.query_by_label("Abyssal runs").is_none(),
            "collapsed by default"
        );
        open_mining(&mut h);
        for label in [
            "Exploration runs",
            "4",
            "+10.00M",
            "+5.00M to +20.00M",
            "+6.50M to +16.00M",
            "Mining runs",
            "2 · sample",
            "+30.0k",
            "0 to +60.0k",
            "1 of 3 drops",
            "Abyssal runs",
            "3 · 1 unrated · sample",
            "-29.00M",
            "-78.00M to +20.00M",
            "Needs 4 rated",
            "-40.00M · 1 run",
            "-3.50M",
            "Mining run",
            "Income 0.00 ISK · Consumables 0.00 ISK · Losses 0.00 ISK · Sales +60,000.00 ISK · Realized +60,000.00 ISK · +60,000.00 ISK/hr",
            "Unsold estimate 120,000.00 ISK · 60,000.00 ISK of estimate replaced by sales",
            "Base yield 10,000 units · Critical bonus 2,000 units from 1 crit · Residue 500 units lost",
            "Events to count",
            "Nothing uncounted inside this run's window",
            "Edit run",
            "Delete run",
        ] {
            assert!(has(&h, label), "missing {label:?}");
        }
        assert_clean(&h, size);
        assert!(
            h.state().activity.action.is_none(),
            "rendering queues nothing"
        );
    }
}

#[test]
fn activity_returns_drill_down_selects_and_deletes_only_on_click() {
    let size = harness::VIEWPORTS[0];
    let mut h = panel(comparison(), size, false);
    h.get_by_label("Activity details").click();
    h.run_steps(2);
    h.get_by_label("Abyssal runs").click();
    h.run_steps(2);
    let rows = |h: &Harness<'_, AppState>| h.query_all_by_label_contains("Abyssal · ").count();
    assert_eq!(rows(&h), 3, "every Abyssal run behind the figures");
    h.get_by_label_contains("ship lost").click();
    h.run_steps(2);
    assert_eq!(h.state().activity.selected, Some(2));
    assert!(h.state().activity.action.is_none());
    h.get_by_label("Delete run").click();
    h.run_steps(2);
    assert_eq!(
        h.state_mut().activity.action.take(),
        Some(Action::DeleteRun(2))
    );
    // An open run has no hourly figure and no fake one.
    h.get_by_label_contains("still running · realized +3,000,000.00 ISK · No hourly figure");
    assert_clean(&h, size);
}

#[test]
fn activity_returns_lp_depth_table_ranks_liquid_offers_above_the_thin_trap() {
    for size in harness::VIEWPORTS {
        let h = panel(cash_out(), size, true);
        let labels = harness::painter_texts(&h.output().shapes);
        for label in [
            "LP cash-out",
            "Bundled demo offers",
            "Demo Defense League · 15,250 LP",
            "Jita IV-4 · Caldari Navy Assembly Plant orders read 2026-11-28 12:00 UTC · current until 2026-11-28 12:05 UTC",
            "Hangar not read for this hub yet · every trade-in is priced at what buying it costs",
            "Balance 15,250 LP",
            "Sales tax at this pilot's current Accounting skill",
            "Rank",
            "LP needed",
            "10,000",
            "15,000",
            "20,000 · short 4,750",
            "ISK per LP",
            "Not ranked",
            "Needs analysis kredits",
            "100 × Ferrogel",
            "Missing market pages",
            "50,000 × Demo Light Missile",
            "+272.38 ISK",
            "+2.72M",
            "4.76M",
            "-2.00M",
            "-40.0k",
            "Bids take all 50,000",
            "10 × Demo Small Shield Booster",
            "+206.67 ISK",
            "10 × Demo Memory Implant",
            "-37.50 ISK",
            "Thin · bids take 2 of 10",
        ] {
            assert!(has(&h, label), "missing {label:?} in {labels:?}");
        }
        // Liquid offers rank above the high-margin implant whose book takes
        // 2 of 10, and every exact figure stays one hover away.
        let y = |label: &str| h.get_by_label(label).rect().center().y;
        assert!(y("+272.38 ISK") < y("+206.67 ISK"));
        assert!(y("+206.67 ISK") < y("-37.50 ISK"));
        assert!(y("-37.50 ISK") < y("Needs analysis kredits"));
        assert_clean(&h, size);
        assert!(h.state().activity.action.is_none());
    }
}

/// Run 1 holds eleven bounties alone; run 2 overlaps its last eleven
/// minutes, so eleven more fit both. A railgun sold after run 1 ended is a
/// late sale its loot could supply. Five rows had no readable time.
fn many_candidates() -> AppState {
    let mut state = comparison();
    let start = NOON - 3 * HOUR;
    let ledger = Ledger {
        runs: vec![
            run(1, Activity::Exploration, start, Some(30 * MIN), 0),
            run(
                2,
                Activity::Exploration,
                start + 19 * MIN,
                Some(30 * MIN),
                0,
            ),
        ],
        lines: vec![Line {
            at: start + MIN,
            ..goods(1, 1, Kind::Loot, RAILGUN, 5, Some(1_000))
        }],
    };
    state.activity.adopt(ledger);
    let bounty = |n: i64, at: i64| Observed {
        pilot: LYRA,
        key: EventKey {
            source: Source::Journal,
            id: n,
        },
        at,
        kind: Kind::Income,
        part: None,
        cents: (n + 1) * ISK,
        type_id: 0,
        name: String::new(),
        units: 0,
        estimate: None,
        estimated_at: None,
        what: "Bounty",
    };
    let mut observed: Vec<Observed> = (0..11)
        .map(|n| bounty(n, start + 2 * MIN + n * MIN))
        .chain((11..22).map(|n| bounty(n, start + 19 * MIN + (n - 11) * MIN)))
        .collect();
    observed.push(Observed {
        key: EventKey {
            source: Source::Transaction,
            id: 99,
        },
        at: start + HOUR,
        kind: Kind::Sale,
        type_id: RAILGUN,
        units: 2,
        cents: 2_500 * ISK,
        what: "Sale",
        ..bounty(99, 0)
    });
    let a = &mut state.activity;
    a.open = true;
    a.select(Some(1));
    a.observed = observed;
    a.observed_for = Some((LYRA, 0));
    a.unreadable = Unreadable {
        journal: 2,
        transactions: 0,
        mining: 3,
    };
    state
}

#[test]
fn activity_returns_every_candidate_is_reachable_and_bulk_shows_what_it_counts() {
    // Tall enough that every control is on screen to click.
    let size = (harness::VIEWPORTS[0].0, 2_400.0);
    let mut h = panel(many_candidates(), size, false);
    h.run_steps(2);
    for label in [
        "Not offered, no readable time: 2 journal rows · 3 mining lines · left unassigned",
        "Count all 11 suggested",
        "Events 1 to 10 of 23",
    ] {
        assert!(has(&h, label), "missing {label:?}");
    }
    // Every suggested event is listed before the bulk count, page or not.
    h.get_by_label("Show what it counts").click();
    h.run_steps(2);
    assert_eq!(
        h.query_all_by_label_contains("Bounty +11.00 ISK").count(),
        1,
        "the 11th suggestion is in the preview though not on this page"
    );
    h.get_by_label("Later events").click();
    h.run_steps(2);
    assert!(has(&h, "Events 11 to 20 of 23"));
    // On this page only the 11th suggestion takes a plain Count.
    assert_eq!(h.query_all_by_label("Count").count(), 1);
    h.get_by_label("Count").click();
    h.run_steps(2);
    assert_eq!(
        h.state_mut().activity.action.take(),
        Some(Action::Assign {
            run: 1,
            keys: vec![EventKey {
                source: Source::Journal,
                id: 10,
            }],
        })
    );
    // The 11th event that fits both runs, then the late sale, on the last
    // page; the late sale is confirmed alone, never in the bulk count.
    h.get_by_label("Later events").click();
    h.run_steps(2);
    assert!(has(&h, "Events 21 to 23 of 23"));
    assert_eq!(h.query_all_by_label("Count in this run").count(), 2);
    assert!(has(&h, "Sold after this run ended · never counted in bulk"));
    h.get_by_label("Confirm late sale").click();
    h.run_steps(2);
    assert_eq!(
        h.state_mut().activity.action.take(),
        Some(Action::ConfirmLateSale {
            run: 1,
            key: EventKey {
                source: Source::Transaction,
                id: 99,
            },
        })
    );
    h.get_by_label("Count all 11 suggested").click();
    h.run_steps(2);
    let Some(Action::Assign { run, keys }) = h.state_mut().activity.action.take() else {
        panic!("bulk count queued nothing");
    };
    assert_eq!(run, 1);
    assert_eq!(keys.len(), 11);
    assert!(keys
        .iter()
        .all(|k| k.source == Source::Journal && k.id < 11));
    assert_clean(&h, size);
}

#[test]
fn activity_returns_lp_ranking_shows_what_the_balance_covers_and_when_offers_expire() {
    let size = harness::VIEWPORTS[0];
    let with = |points: Option<i64>| {
        let mut state = cash_out();
        state.wallet = LoadState::Ready(WalletData {
            loyalty: points
                .map(|p| LoyaltyPointItem {
                    corporation_id: LEAGUE,
                    loyalty_points: p,
                })
                .into_iter()
                .collect(),
            ..Default::default()
        });
        state
    };
    // Exactly enough for the booster's 15,000 LP.
    let h = panel(with(Some(15_000)), size, true);
    assert!(has(&h, "Balance 15,000 LP"));
    assert!(has(&h, "15,000"), "covered, so no shortfall");
    assert!(has(&h, "20,000 · short 5,000"));
    assert!(has(&h, "10,000"));
    // Not enough for any of them.
    let h = panel(with(Some(1)), size, true);
    assert!(has(&h, "10,000 · short 9,999"));
    // Cleared: no balance to check, so every figure says hypothetical.
    let h = panel(with(None), size, true);
    assert!(has(&h, "No LP balance read · every figure is hypothetical"));
    assert!(has(&h, "10,000 · hypothetical"));
    assert_clean(&h, size);
    // A live copy past its own expiry: shown, never ranked, one click from
    // a refresh.
    let mut state = with(Some(15_250));
    let lp = &mut state.activity.lp;
    let mut store = (**lp.store.as_ref().unwrap()).clone();
    store.fetched_at = NOON - 600;
    store.expires_at = NOON - 60;
    lp.store = Some(Arc::new(store));
    lp.origin = Some(Origin::Current {
        fetched_at: NOON - 600,
    });
    let mut h = panel(state, size, true);
    assert!(has(
        &h,
        "Offers read 2026-11-28 11:50 UTC · expired 2026-11-28 11:59 UTC, not ranked until refreshed"
    ));
    assert!(
        h.query_all_by_label("Offers expired · refresh the store")
            .count()
            >= 3
    );
    assert!(h.query_by_label("+272.38 ISK").is_none());
    h.get_by_label("Refresh offers").click();
    h.run_steps(2);
    assert_eq!(
        h.state_mut().activity.action.take(),
        Some(Action::LoadStore(LEAGUE))
    );
    assert_clean(&h, size);
}

#[cfg(target_os = "linux")]
#[test]
fn activity_returns_comparison_and_lp_depth_snapshots() {
    if !harness::adapter_available_or_skip("Activity returns snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut h = panel(comparison(), size, false);
        open_mining(&mut h);
        h.snapshot_options(
            format!(
                "card_701/activity_comparison_{}x{}",
                size.0 as u32, size.1 as u32
            ),
            &harness::snapshot_options(),
        );
        results.extend(h.take_snapshot_results());
        let mut h = panel(cash_out(), size, true);
        h.run_steps(2);
        h.snapshot_options(
            format!(
                "card_701/lp_cash_out_depth_{}x{}",
                size.0 as u32, size.1 as u32
            ),
            &harness::snapshot_options(),
        );
        results.extend(h.take_snapshot_results());
    }
    drop(results);
}
