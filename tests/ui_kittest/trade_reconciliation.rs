//! Realized trading profit and fee-aware repricing (#691): AccessKit labels,
//! interaction and Linux pixel snapshots for a reconciled ledger with a
//! ranked repricing move, and for an unmatched sale beside a stale order
//! book. Both panels render from `AppState` alone: no shell, runtime,
//! database or network.

use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::app::state::{
    AppState, CharacterOrdersData, MarketData, MarketSelection, PublicOrdersData,
};
use mimir::app::trade_reconciliation::{Action, Fee, FeeKind, Fill, Gap, Ledger};
use mimir::esi::models::{CharacterOrder, RegionalOrder};
use mimir::names::resolver::NameResolver;
use mimir::storage::repositories::CharacterRow;

const LYRA: i64 = 900000001;
const ORION: i64 = 900000002;
const TRIT: i64 = 34;
const PYE: i64 = 35;
const JITA: i64 = 60003760;
const FORGE: i64 = 10000002;
const NOV_20: i64 = 1_795_132_800;
const DAY: i64 = 86_400;
const JITA_NAME: &str = "Jita IV - Moon 4 - Caldari Navy Assembly Plant";

fn fill(owner: i64, id: i64, at: i64, kind: i64, units: i64, isk: i64, buy: bool) -> Fill {
    Fill {
        owner,
        id,
        at,
        type_id: kind,
        location: JITA,
        units,
        unit_cents: isk * 100,
        buy,
        personal: true,
    }
}

fn fee(owner: i64, id: i64, kind: FeeKind, isk: i64, trade: Option<i64>) -> Fee {
    Fee {
        owner,
        id,
        at: NOV_20,
        kind,
        cents: isk * 100,
        trade,
    }
}

/// 36 hours before the state's clock: the demo anchor in demo mode, the
/// real clock in live mode, so live fixtures never expire with time.
fn issued(state: &AppState) -> String {
    (state.now_utc() - chrono::Duration::hours(36)).to_rfc3339()
}

fn order(id: i64, buy: bool, price: f64, remaining: i64, issued: &str) -> CharacterOrder {
    CharacterOrder {
        order_id: id,
        type_id: TRIT,
        region_id: FORGE,
        location_id: JITA,
        price,
        volume_remain: remaining,
        volume_total: remaining,
        is_buy_order: buy,
        issued: issued.into(),
        duration: 90,
        escrow: buy.then_some(price * remaining as f64),
        ..Default::default()
    }
}

fn rival(id: i64, buy: bool, price: f64, units: i64, issued: &str) -> RegionalOrder {
    RegionalOrder {
        order_id: id,
        type_id: TRIT,
        location_id: JITA,
        price,
        volume_remain: units,
        volume_total: units,
        is_buy_order: buy,
        issued: issued.into(),
        duration: 90,
        ..Default::default()
    }
}

/// Lyra buys 12 Tritanium at 100 ISK and sells 1 at 130 ISK with a named
/// 5 ISK tax: +25.00 ISK realized, 11 open at cost. Orion holds Pyerite.
/// Lyra lists 10 Tritanium at 130 and bids 90 for 20 while rivals ask 120
/// for 50 and bid 95 for 40, enough depth for both. Unmatched: Orion also
/// sells 2 Tritanium with no purchase of his own and a named 6 ISK tax, a
/// broker fee names no sale, a tax names a trade that is not stored, and
/// the book is not current.
fn fixture(unmatched: bool) -> AppState {
    let mut state = AppState::new(!unmatched);
    state.characters = [(LYRA, "Lyra Vale"), (ORION, "Orion Shore")]
        .into_iter()
        .map(|(character_id, name)| CharacterRow {
            character_id,
            name: name.into(),
            ..Default::default()
        })
        .collect();
    state.active_character_id = Some(LYRA);
    let mut ledger = Ledger {
        fills: vec![
            fill(LYRA, 1, NOV_20, TRIT, 12, 100, true),
            fill(LYRA, 2, NOV_20 + 3_600, TRIT, 1, 130, false),
            fill(ORION, 3, NOV_20, PYE, 5, 20, true),
        ],
        fees: vec![fee(LYRA, 9, FeeKind::SalesTax, 5, Some(2))],
        ..Default::default()
    };
    if unmatched {
        ledger
            .fills
            .push(fill(ORION, 4, NOV_20 + 7_200, TRIT, 2, 130, false));
        ledger.fees.push(fee(ORION, 10, FeeKind::Broker, 3, None));
        ledger
            .fees
            .push(fee(ORION, 11, FeeKind::SalesTax, 6, Some(4)));
        ledger
            .fees
            .push(fee(LYRA, 12, FeeKind::SalesTax, 2, Some(99)));
    }
    let at = issued(&state);
    state.trade.adopt(ledger);
    state.market = mimir::app::state::LoadState::Ready(MarketData {
        selection: MarketSelection {
            type_id: TRIT,
            type_name: "Tritanium".into(),
            region_id: FORGE,
            character_id: Some(LYRA),
        },
        public_orders: Ok(PublicOrdersData {
            orders: vec![
                rival(80, false, 120.0, 50, &at),
                rival(81, true, 95.0, 40, &at),
                rival(70, false, 130.0, 10, &at),
            ],
            truncated: false,
        }),
        history: Ok(Vec::new()),
        character_orders: Ok(CharacterOrdersData {
            orders: vec![
                order(70, false, 130.0, 10, &at),
                order(71, true, 90.0, 20, &at),
            ],
            truncated: false,
        }),
    });
    state
}

const ITEMS: [&str; 11] = [
    "Item A", "Item B", "Item C", "Item D", "Item E", "Item F", "Item G", "Item H", "Item I",
    "Item J", "Item K",
];

fn resolver() -> NameResolver {
    let mut resolver = NameResolver::new();
    resolver.insert(TRIT, "Tritanium".into());
    resolver.insert(PYE, "Pyerite".into());
    resolver.insert(JITA, JITA_NAME.into());
    for (i, name) in ITEMS.iter().enumerate() {
        resolver.insert(200 + i as i64, (*name).into());
    }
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
                    mimir::ui::wallet::show_trade(ui, state, &names);
                    if let mimir::app::state::LoadState::Ready(bundle) = state.market.clone() {
                        mimir::ui::market::show_repricing(ui, state, &bundle, &names);
                    }
                });
            },
            state,
        )
}

fn expand(h: &mut Harness<'_, AppState>) {
    h.get_by_label("Trading details").click();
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
        for id in [LYRA, ORION, JITA, FORGE] {
            assert!(!text.contains(&id.to_string()), "raw identifier {text:?}");
        }
    }
}

#[test]
fn realized_trade_return_reconciled_ledger_and_ranked_move_label_every_figure() {
    for size in harness::VIEWPORTS {
        let mut h = panel(fixture(false), size);
        h.get_by_label("Realized +25.00 ISK");
        h.get_by_label(
            "FIFO per pilot · the oldest purchase lot sells first · Amounts round to 0.01 ISK, ties to even",
        );
        assert!(
            h.query_by_label("Realized profit kept").is_none(),
            "collapsed by default"
        );
        expand(&mut h);
        for label in [
            "Cash received · matched sales",
            "+130.00 ISK",
            "Cost recovered · FIFO lots",
            "-100.00 ISK",
            "Sales tax on matched sales",
            "-5.00 ISK",
            "Broker and relist fees on matched sales",
            "Realized profit kept",
            "+25.00 ISK",
            "Open lots at cost",
            "Tritanium",
            "Pyerite",
            "1,100.00 ISK",
            "Include Lyra Vale in trading",
            "Include Orion Shore in trading",
            "Repricing after fees",
            "1 · Tritanium · Buy · 20 at 90.00 ISK · Jita IV - Moon 4 - Caldari Navy Assembly Plant",
            "Move to 95.01 ISK · best rival 95.00 ISK × 40 · 40 units ahead",
            "Relist fee 100.00 ISK · break-even 101.00 ISK · net after fees +119.80 ISK",
            "2 · Tritanium · Sell · 10 at 130.00 ISK · Jita IV - Moon 4 - Caldari Navy Assembly Plant",
            "Move to 119.90 ISK · best rival 120.00 ISK × 50 · 50 units ahead",
            // 118.92 ISK breaks even exactly; EVE accepts 119.00 at this price.
            "Relist fee 100.00 ISK · break-even 119.00 ISK · net after fees +9.08 ISK",
            "Idle 1d 12h · expires in 88d 12h",
        ] {
            assert!(has(&h, label), "missing {label:?}");
        }
        assert!(h.query_by_label_contains("Unmatched sales").is_none());
        assert!(h.query_by_label_contains("Fees ").is_none());
        assert!(h.query_by_label_contains("History gap").is_none());
        assert!(h.query_by_label_contains("Thin book").is_none());
        assert!(h.query_by_label_contains("out of date").is_none());
        assert_clean(&h, size);
        assert!(h.state().trade.action.is_none(), "rendering queues nothing");
    }
}

#[test]
fn realized_trade_return_unmatched_sale_and_stale_book_are_never_counted_or_ranked() {
    for size in harness::VIEWPORTS {
        let mut h = panel(fixture(true), size);
        h.get_by_label(
            "Unmatched sales · 2 units · 260.00 ISK received · no purchase lot, not counted as profit",
        );
        h.get_by_label("Realized +25.00 ISK");
        expand(&mut h);
        for label in [
            "Tritanium · Orion Shore · 2 units unmatched · 260.00 ISK · 2026-11-20",
            "Cover 2 Tritanium from Lyra Vale",
            "Fees on unmatched sales · Sales tax 6.00 ISK · Broker and relist fees 0.00 ISK",
            "Fees with no sale named · Sales tax 0.00 ISK · Broker and relist fees 3.00 ISK · 1 journal line",
            "Fees naming a trade not stored here · Sales tax 2.00 ISK · Broker and relist fees 0.00 ISK · 1 journal line",
            "No order is worth repricing after fees",
            "Not ranked",
            "Tritanium · Sell · Jita IV - Moon 4 - Caldari Navy Assembly Plant · Order book out of date · refresh before repricing",
            "Tritanium · Buy · Jita IV - Moon 4 - Caldari Navy Assembly Plant · Order book out of date · refresh before repricing",
        ] {
            assert!(has(&h, label), "missing {label:?}");
        }
        assert!(h
            .query_all_by_label_contains("Order book out of date")
            .next()
            .is_some());
        assert!(h.query_by_label_contains("Move to").is_none());
        assert!(h.query_by_label_contains("1 · Tritanium").is_none());
        assert_clean(&h, size);
    }
}

#[test]
fn realized_trade_return_moves_and_selection_need_explicit_clicks() {
    let mut h = panel(fixture(true), harness::VIEWPORTS[0]);
    expand(&mut h);
    assert!(h.state().trade.action.is_none());
    h.get_by_label("Cover 2 Tritanium from Lyra Vale").click();
    h.run_steps(2);
    assert_eq!(
        h.state_mut().trade.action.take(),
        Some(Action::Cover {
            from: LYRA,
            to: ORION,
            sale: 4,
            units: 2
        })
    );
    h.get_by_label("Include Orion Shore in trading").click();
    h.run_steps(2);
    assert!(h.state().trade.excluded.contains(&ORION));
    assert!(
        h.query_by_label_contains("Unmatched sales").is_none(),
        "an excluded pilot's sale leaves the totals"
    );
    h.get_by_label("Include Lyra Vale in trading").click();
    h.run_steps(2);
    h.get_by_label("Realized 0.00 ISK");
}

/// Lyra bought 2 Tritanium on 20 November, then a refresh left a gap
/// before her 23 November sale; Orion has 9 more unmatched sales and Lyra
/// holds 11 different items.
fn long_lists() -> AppState {
    let mut state = fixture(false);
    let mut ledger = Ledger {
        fills: vec![
            fill(LYRA, 1, NOV_20, TRIT, 2, 100, true),
            fill(LYRA, 30, NOV_20 + 3 * DAY, TRIT, 1, 130, false),
        ],
        gaps: vec![Gap {
            owner: LYRA,
            after_at: NOV_20,
            after_id: 1,
            before_at: NOV_20 + 3 * DAY,
            before_id: 30,
        }],
        ..Default::default()
    };
    for i in 0..9 {
        ledger
            .fills
            .push(fill(ORION, 40 + i, NOV_20 + DAY + i, PYE, 1, 20, false));
    }
    for (i, _) in ITEMS.iter().enumerate() {
        let i = i as i64;
        ledger.fills.push(fill(
            LYRA,
            60 + i,
            NOV_20 + 4 * DAY,
            200 + i,
            1,
            100 - i,
            true,
        ));
    }
    state.trade.adopt(ledger);
    state
}

#[test]
fn realized_trade_return_history_gap_and_long_lists_stay_reachable() {
    let size = harness::VIEWPORTS[0];
    let mut h = panel(long_lists(), size);
    expand(&mut h);
    h.get_by_label(
        "History gap · Lyra Vale · 2026-11-20 to 2026-11-23 · 2 units bought before it set aside",
    );
    h.get_by_label(
        "Tritanium · Lyra Vale · 1 unit unmatched · 130.00 ISK · 2026-11-23 · after a history gap",
    );
    let rows = |h: &Harness<'_, AppState>| h.query_all_by_label_contains(" unmatched · ").count();
    assert_eq!(rows(&h), 8);
    h.get_by_label("2 more unmatched sales");
    h.get_by_label("Show all 10 unmatched sales").click();
    h.run_steps(2);
    assert_eq!(rows(&h), 10);
    h.get_by_label("Show fewer unmatched sales");
    assert!(
        h.query_by_label("Item K").is_none(),
        "the 11th holding starts hidden"
    );
    h.get_by_label("Show all 11 holdings").click();
    h.run_steps(2);
    h.get_by_label("Item K");
    h.get_by_label("Show fewer holdings");
    assert_clean(&h, size);
}

#[cfg(target_os = "linux")]
#[test]
fn realized_trade_return_reconciled_and_unmatched_snapshots() {
    if !harness::adapter_available_or_skip("Trade reconciliation snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, unmatched) in [("reconciled", false), ("unmatched_stale_book", true)] {
        for size in harness::VIEWPORTS {
            let mut h = panel(fixture(unmatched), size);
            expand(&mut h);
            h.snapshot_options(
                format!("card_691/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
