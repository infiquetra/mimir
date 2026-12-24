use super::*;
use crate::{
    app::basket::{executable_orders, HUBS},
    esi::{endpoints::basket::BookIssue, models::RegionalOrder},
};

const NOW: i64 = 1700000000;
const HOME: Destination = HUBS[0].destination;

fn order(kind: i64, qty: i64, price: f64, buy: bool) -> RegionalOrder {
    RegionalOrder {
        type_id: kind,
        volume_remain: qty,
        volume_total: qty,
        min_volume: 1,
        location_id: HOME.station,
        price,
        is_buy_order: buy,
        range: "station".into(),
        ..Default::default()
    }
}

fn fixture() -> (Requirements, Snapshot, Assumptions) {
    let needs = Requirements {
        product: 36,
        quantities: BTreeMap::from([(34, 5), (35, 1), (36, 1)]),
        purchases: BTreeMap::from([(34, 5)]),
        job_value_units: BTreeMap::from([(34, 5), (35, 1)]),
        incomplete: false,
    };
    let page = |orders| Book {
        orders,
        pages: 1,
        expected: 1,
        observed_at: NOW - 30,
        expires_at: NOW + 30,
        issue: None,
    };
    let books = BTreeMap::from([
        (
            34,
            page(vec![
                order(34, 3, 15., false),
                order(34, 2, 10., false),
                order(34, 5, 8., true),
            ]),
        ),
        (35, page(vec![order(35, 1, 135., false)])),
        (
            36,
            page(vec![order(36, 1, 1100., false), order(36, 1, 1000., true)]),
        ),
    ]);
    let assumptions = Assumptions {
        sale: Some(SaleFees {
            relists: 1,
            ..Default::default()
        }),
        system_index: Some(0.05),
        structure_cost_bonus: Some(0.),
        facility: Some(0.01),
        available: Some(Default::default()),
    };
    (
        needs,
        Snapshot {
            destination: HOME,
            books,
        },
        assumptions,
    )
}

#[test]
fn plan_quote_basket_depth_cash_and_foregone_proceeds() {
    let (needs, snapshot, mut assumptions) = fixture();
    let full = price(&needs, HOME, Some(&snapshot), &assumptions, NOW);
    assert_eq!(full.subtotal, 65.);
    assert_eq!(full.lines[0].ask.levels_consumed, 2);
    assert_eq!(full.lines[0].bought, 5);
    // Job value 65 + 135 = 200, at 5% index + 1% facility + 4% SCC.
    assert!((full.job_fees.unwrap() - 20.).abs() < 1e-9);
    assert_eq!(full.build, Some(85.));
    assert_eq!(full.buy_finished, Some(1100.));
    assert_eq!(full.immediate.unwrap().net, 925.);
    assert_eq!(full.listed.unwrap().net, 725.);
    assert_eq!(full.profit, Some(640.));
    assert_eq!(full.winner, Some("Build"));
    assumptions.available = Some(BTreeMap::from([(34, 2)]));
    let held = price(&needs, HOME, Some(&snapshot), &assumptions, NOW);
    assert_eq!(held.lines[0].bought, 3);
    assert_eq!(held.cash, Some(55.)); // 2 x 10 + 1 x 15 + jobs
    assert_eq!(held.opportunity, Some(14.8)); // 2 x 8 after sales tax
    assert_eq!(held.build, Some(69.8));
}

#[test]
fn plan_quote_basket_job_fee_uses_unresearched_quantities_and_the_structure_bonus() {
    let (mut needs, snapshot, mut assumptions) = fixture();
    // An ME 10 blueprint needs 5 of type 34 where an unresearched one
    // needs 6. Purchases stay at 65; the job value is 65 x 6/5 + 135.
    needs.job_value_units.insert(34, 6);
    let report = price(&needs, HOME, Some(&snapshot), &assumptions, NOW);
    assert_eq!(report.subtotal, 65.);
    assert!((report.job_fees.unwrap() - 21.3).abs() < 1e-9);
    // A 4% structure bonus takes 4% off the 5% index and nothing else:
    // 213 x (4.8% + 1% + 4%).
    assumptions.structure_cost_bonus = Some(0.04);
    let report = price(&needs, HOME, Some(&snapshot), &assumptions, NOW);
    assert!((report.job_fees.unwrap() - 20.874).abs() < 1e-9);
}

#[test]
fn plan_quote_basket_multiple_orders_at_one_price_share_a_depth_level() {
    let orders = [order(34, 2, 10., false), order(34, 3, 10., false)];
    let fill = station_fill(&orders, HOME.station, 34, 5, false);
    assert_eq!(fill.total_cost, 50.);
    assert_eq!(fill.levels_consumed, 1);
}

#[test]
fn plan_quote_basket_sixth_unit_has_no_price() {
    let (mut needs, snapshot, assumptions) = fixture();
    needs.quantities.insert(34, 6);
    needs.purchases.insert(34, 6);
    let partial = price(&needs, HOME, Some(&snapshot), &assumptions, NOW);
    assert_eq!(partial.subtotal, 65.);
    assert_eq!(partial.lines[0].missing, 1);
    assert_eq!(partial.winner, None);
    assert_eq!(partial.profit, None);
    assert_eq!(partial.cash, None);
}

#[test]
fn plan_quote_basket_incomplete_stale_or_missing_inputs_cannot_win() {
    let (mut needs, mut snapshot, mut assumptions) = fixture();
    let check = |needs: &Requirements, snapshot: &Snapshot, a: &Assumptions, d, now| {
        let report = price(needs, d, Some(snapshot), a, now);
        assert!(report.winner.is_none() && report.profit.is_none());
        report.subtotal
    };
    assert_eq!(
        check(&needs, &snapshot, &assumptions, HUBS[1].destination, NOW),
        0.
    );
    assert_eq!(check(&needs, &snapshot, &assumptions, HOME, NOW + 30), 0.);
    needs.incomplete = true;
    assert_eq!(check(&needs, &snapshot, &assumptions, HOME, NOW), 65.);
    needs.incomplete = false;
    for incomplete in [
        Assumptions {
            sale: None,
            ..assumptions.clone()
        },
        Assumptions {
            system_index: None,
            ..assumptions.clone()
        },
        Assumptions {
            facility: Some(f64::NAN),
            ..assumptions.clone()
        },
        Assumptions {
            structure_cost_bonus: None,
            ..assumptions.clone()
        },
    ] {
        assert_eq!(check(&needs, &snapshot, &incomplete, HOME, NOW), 65.);
    }
    snapshot.books.get_mut(&36).unwrap().expected = 2;
    assert_eq!(check(&needs, &snapshot, &assumptions, HOME, NOW), 65.);
    snapshot.books.get_mut(&36).unwrap().expected = 1;
    snapshot.books.get_mut(&35).unwrap().issue = Some(BookIssue::RateLimited);
    assert_eq!(check(&needs, &snapshot, &assumptions, HOME, NOW), 65.);
    snapshot.books.remove(&35);
    assert_eq!(check(&needs, &snapshot, &assumptions, HOME, NOW), 65.);
    assumptions.available = None;
    assert_eq!(check(&needs, &snapshot, &assumptions, HOME, NOW), 0.);
}

#[test]
fn plan_quote_basket_unreachable_station_bids_and_remote_asks_excluded() {
    let graph = crate::starmap::UniverseGraph::shared_bundled().unwrap();
    let mut remote = order(36, 1, 2000., true);
    remote.location_id = 123;
    remote.system_id = graph.resolve_system("Perimeter").unwrap();
    for (range, buy, expected) in [
        ("station", true, 0),
        ("solarsystem", true, 0),
        ("1", true, 1),
        ("region", true, 1),
        ("region", false, 0),
    ] {
        remote.range = range.into();
        remote.is_buy_order = buy;
        assert_eq!(
            executable_orders(&[remote.clone()], HUBS[0], Some(&graph)).len(),
            expected
        );
    }
    let (needs, mut snapshot, assumptions) = fixture();
    snapshot.books.get_mut(&36).unwrap().orders[1].location_id = 123;
    let report = price(&needs, HOME, Some(&snapshot), &assumptions, NOW);
    assert_eq!(report.lines[2].issue, Some("Bid shortfall"));
    assert_eq!(report.winner, None);
}

#[test]
fn plan_quote_basket_one_relist_erases_margin() {
    let (needs, mut snapshot, assumptions) = fixture();
    let product = snapshot.books.get_mut(&36).unwrap();
    product.orders[1].price = 250.;
    let report = price(&needs, HOME, Some(&snapshot), &assumptions, NOW);
    assert!(report.relist_risk);
    assert_eq!(report.profit, Some(-53.75));
}
