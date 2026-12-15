//! Regression cases for the colony forecast (#694). Pin and
//! commodity ids are the real ones so capacities and volumes come
//! from the bundled tables; pin ids are small fixture identities.

use super::sim::Program;
use super::*;
use crate::app::state::SelectedColonyDetail;
use crate::esi::models::{
    ExtractorDetails, PinContent, PlanetColony, PlanetLink, PlanetPin, PlanetRoute,
};
use crate::names::planet_schematics::{PlanetSchematic, SchematicTypeQty};

const LAUNCHPAD: i64 = 2256;
const STORAGE: i64 = 2562;
const BASIC: i64 = 2481;
const ADVANCED: i64 = 2480;
const EXTRACTOR: i64 = 3068;

const AQUEOUS: i64 = 2268;
const PLASMA: i64 = 2308;
const WATER: i64 = 3645;
const PLASMOIDS: i64 = 2389;
const SUPERCONDUCTORS: i64 = 9838;

const OIL: i64 = 3691;
const UKOMI: i64 = 17136;
const BROADCAST_NODE: i64 = 2867;

/// Fixture-only schematic: ten Superconductors in, one small unit
/// out, so its output never fills the pad it draws from.
const ASSEMBLY: i64 = 9001;
/// Fixture-only schematics for contention cases. `BULK` turns the
/// same ten Superconductors into one 50 cubic metre unit; the
/// `_B` pair does the same from Plasmoids.
const BULK: i64 = 9002;
const ASSEMBLY_B: i64 = 9003;
const BULK_B: i64 = 9004;
/// The bundled Ukomi Superconductor schematic: ten Synthetic Oil
/// and ten Superconductors in, three units out, every hour.
const UKOMI_SCHEMATIC: i64 = 89;
const HOUR: i64 = 3600;
const DAY: i64 = 86_400;

fn t0() -> i64 {
    parse_esi_instant("2026-12-01T12:00:00Z").expect("fixture instant")
}

fn stamp(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0)
        .expect("fixture time")
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

fn catalogue() -> PlanetSchematicsRef {
    let mut data = PlanetSchematicsRef::load_bundled().expect("bundled loads");
    for (schematic_id, name, input, output) in [
        (ASSEMBLY, "Fixture Assembly", SUPERCONDUCTORS, WATER),
        (BULK, "Fixture Bulk", SUPERCONDUCTORS, BROADCAST_NODE),
        (ASSEMBLY_B, "Fixture Assembly B", PLASMOIDS, WATER),
        (BULK_B, "Fixture Bulk B", PLASMOIDS, BROADCAST_NODE),
    ] {
        data.schematics.push(PlanetSchematic {
            schematic_id,
            name: name.into(),
            cycle_time: HOUR,
            pins: vec![ADVANCED],
            inputs: vec![SchematicTypeQty {
                type_id: input,
                quantity: 10,
            }],
            output: SchematicTypeQty {
                type_id: output,
                quantity: 1,
            },
        });
    }
    data
}

fn store(pin_id: i64, type_id: i64, contents: &[(i64, i64)]) -> PlanetPin {
    PlanetPin {
        pin_id,
        type_id,
        contents: contents
            .iter()
            .map(|&(type_id, amount)| PinContent { type_id, amount })
            .collect(),
        ..Default::default()
    }
}

fn factory(pin_id: i64, type_id: i64, schematic: i64) -> PlanetPin {
    PlanetPin {
        pin_id,
        type_id,
        schematic_id: Some(schematic),
        ..Default::default()
    }
}

fn extractor(pin_id: i64, product: i64, qty: i64, install: i64, expiry: i64) -> PlanetPin {
    PlanetPin {
        pin_id,
        type_id: EXTRACTOR,
        install_time: stamp(install),
        expiry_time: Some(stamp(expiry)),
        extractor_details: Some(ExtractorDetails {
            product_type_id: Some(product),
            qty_per_cycle: Some(qty),
            cycle_time: Some(HOUR),
        }),
        ..Default::default()
    }
}

fn link(a: i64, b: i64) -> PlanetLink {
    PlanetLink {
        source_pin_id: a,
        destination_pin_id: b,
        link_level: 0,
    }
}

fn route(from: i64, to: i64, commodity: i64) -> PlanetRoute {
    PlanetRoute {
        route_id: from * 1000 + to,
        source_pin_id: from,
        destination_pin_id: to,
        content_type_id: commodity,
        quantity: 0.0,
        waypoints: Vec::new(),
    }
}

fn routed(from: i64, to: i64, commodity: i64, quantity: f64) -> PlanetRoute {
    PlanetRoute {
        quantity,
        ..route(from, to, commodity)
    }
}

fn run(detail: &PlanetColonyDetail, state_at: i64, now: i64, days: i64) -> Forecast {
    forecast(
        &Inputs {
            detail,
            schematics: &catalogue(),
            state_at,
            now,
            horizon_end: now + days * DAY,
            expected_pins: detail.pins.len() as i64,
        },
        &[],
    )
}

fn of(forecast: &Forecast, kind: StallKind) -> Vec<&Warning> {
    forecast
        .warnings
        .iter()
        .filter(|w| w.kind == kind)
        .collect()
}

/// One launchpad feeding `factories` fixture assemblies, each
/// routed in and out, plus an unrouted storage pin that is linked
/// but never routed.
fn shared_buffer(factories: i64, routed_units: i64, unrouted_units: i64) -> PlanetColonyDetail {
    let mut detail = PlanetColonyDetail {
        pins: vec![
            store(1, LAUNCHPAD, &[(SUPERCONDUCTORS, routed_units)]),
            store(2, STORAGE, &[(SUPERCONDUCTORS, unrouted_units)]),
        ],
        links: vec![link(1, 2)],
        routes: Vec::new(),
    };
    for pin in 10..10 + factories {
        detail.pins.push(factory(pin, ADVANCED, ASSEMBLY));
        detail.links.push(link(1, pin));
        detail.links.push(link(2, pin));
        detail.routes.push(route(1, pin, SUPERCONDUCTORS));
        detail.routes.push(route(pin, 1, WATER));
    }
    detail
}

fn chain() -> PlanetColonyDetail {
    PlanetColonyDetail {
        pins: vec![
            store(
                1,
                LAUNCHPAD,
                &[
                    (AQUEOUS, 6000),
                    (PLASMA, 6000),
                    (WATER, 80),
                    (PLASMOIDS, 80),
                ],
            ),
            extractor(2, AQUEOUS, 2000, t0() - HOUR / 2, t0() + 2 * DAY),
            extractor(3, PLASMA, 2000, t0() - HOUR / 2, t0() + 2 * DAY),
            factory(4, BASIC, 121),
            factory(5, BASIC, 122),
            factory(6, ADVANCED, 65),
        ],
        links: (2..=6).map(|pin| link(1, pin)).collect(),
        routes: vec![
            route(2, 1, AQUEOUS),
            route(3, 1, PLASMA),
            route(1, 4, AQUEOUS),
            route(1, 5, PLASMA),
            route(4, 1, WATER),
            route(5, 1, PLASMOIDS),
            route(1, 6, WATER),
            route(1, 6, PLASMOIDS),
            route(6, 1, SUPERCONDUCTORS),
        ],
    }
}

#[test]
fn colony_intervention_complete_wired_p0_to_p2_chain() {
    let forecast = run(&chain(), t0(), t0(), 14);
    assert!(forecast.issues.is_empty(), "{:?}", forecast.issues);
    assert_eq!(forecast.route_status, RouteStatus::Verified);
    assert_eq!(forecast.wired_factories, 3);
    // Each commodity has one consumer, so one order of service
    // plus the stock-only comparison run.
    assert_eq!(forecast.runs, 2);

    let expiries = of(&forecast, StallKind::ExtractorExpiry);
    assert_eq!(expiries.len(), 2);
    for expiry in &expiries {
        assert_eq!(expiry.window, Window::Exact(t0() + 2 * DAY));
        assert_eq!(expiry.basis, Basis::Observed);
        assert_eq!(expiry.kind.transfer(), Transfer::Restart);
    }
    let starved = of(&forecast, StallKind::InputStarvation);
    assert_eq!(starved.len(), 3, "{starved:?}");
    let when = |commodity: i64| {
        let warning = starved
            .iter()
            .find(|w| w.commodity == commodity)
            .unwrap_or_else(|| panic!("no starvation on commodity {commodity}"));
        assert!(matches!(warning.window, Window::Exact(_)), "{warning:?}");
        assert_eq!(warning.kind.transfer(), Transfer::Import);
        assert_eq!(warning.target.map(|t| t.pin_type_id), Some(LAUNCHPAD));
        warning.window.earliest()
    };
    let (water_factory, plasmoid_factory) = (when(AQUEOUS), when(PLASMA));
    // The refinery starves on whichever basic commodity dries up
    // first, and only after its supplier has.
    let refinery = starved
        .iter()
        .find(|w| w.schematic.as_deref() == Some("Superconductors"))
        .expect("refinery starvation");
    assert!(refinery.window.earliest() > water_factory.min(plasmoid_factory));
    assert!(water_factory > t0() && plasmoid_factory > t0());
    // Extraction kept the basic factories running past what the
    // observed 6,000 units alone would allow (two cycles).
    assert!(water_factory > t0() + HOUR);
    assert!(starved.iter().all(|w| w.basis == Basis::Modeled));
    assert!(of(&forecast, StallKind::OutputOverflow).is_empty());
    assert_eq!(
        forecast.first_stall,
        Some(Window::Exact(water_factory.min(plasmoid_factory)))
    );
    assert_eq!(
        forecast.assumptions,
        vec![
            Assumption::Snapshot,
            Assumption::NoPilotAction,
            Assumption::ModeledYield
        ]
    );
}

#[test]
fn colony_intervention_thirty_routed_units_run_exactly_three_cycles() {
    let detail = shared_buffer(1, 30, 1000);
    let forecast = run(&detail, t0(), t0(), 14);
    assert!(forecast.issues.is_empty(), "{:?}", forecast.issues);
    assert_eq!(forecast.route_status, RouteStatus::Verified);
    let starved = of(&forecast, StallKind::InputStarvation);
    assert_eq!(starved.len(), 1);
    let warning = starved[0];
    // 30 routed units at 10 per cycle: three cycles, then idle.
    // The 1,000 units in the linked but unrouted storage pin are
    // never drawn.
    assert_eq!(warning.cycles, Some((3, 3)));
    assert_eq!(warning.window, Window::Exact(t0() + 3 * HOUR));
    assert_eq!(warning.commodity, SUPERCONDUCTORS);
    assert_eq!(warning.basis, Basis::Observed);
    assert_eq!(warning.schematic.as_deref(), Some("Fixture Assembly"));
    assert_eq!(warning.demand, Some((10, HOUR)));
    assert_eq!(
        warning.target,
        Some(Target {
            pin_id: 1,
            pin_type_id: LAUNCHPAD,
            commodity: SUPERCONDUCTORS
        })
    );
    let schematics = catalogue();
    let inputs = Inputs {
        detail: &detail,
        schematics: &schematics,
        state_at: t0(),
        now: t0(),
        horizon_end: t0() + 14 * DAY,
        expected_pins: detail.pins.len() as i64,
    };
    assert_eq!(units_to_sustain(&inputs, 10, SUPERCONDUCTORS, 3), Some(0));
    assert_eq!(units_to_sustain(&inputs, 10, SUPERCONDUCTORS, 5), Some(20));
    // Importing those 20 units moves the stall out by two cycles.
    let refilled = forecast_with(&inputs, 1, SUPERCONDUCTORS, 20);
    assert_eq!(refilled.moved, vec![20]);
    assert_eq!(
        of(&refilled, StallKind::InputStarvation)[0].window,
        Window::Exact(t0() + 5 * HOUR)
    );
    assert!(refilled.assumptions.contains(&Assumption::Preview));
}

fn forecast_with(inputs: &Inputs<'_>, pin_id: i64, commodity: i64, units: i64) -> Forecast {
    forecast(
        inputs,
        &[Intervention {
            at: inputs.now,
            pin_id,
            commodity,
            units,
        }],
    )
}

#[test]
fn colony_intervention_unrouted_or_disconnected_pin_is_indeterminate() {
    // An installed schematic with no route edges proves nothing.
    let mut bare = shared_buffer(1, 30, 1000);
    bare.routes.clear();
    let forecast = run(&bare, t0(), t0(), 14);
    assert_eq!(forecast.route_status, RouteStatus::Indeterminate);
    assert!(forecast.warnings.is_empty(), "{:?}", forecast.warnings);
    assert_eq!(forecast.first_stall, None);
    assert_eq!(
        forecast.issues,
        vec![
            Issue::new(IssueKind::NoInputRoute, ADVANCED, SUPERCONDUCTORS),
            Issue::new(IssueKind::NoOutputRoute, ADVANCED, WATER),
        ]
    );
    assert!(forecast
        .assumptions
        .contains(&Assumption::VerifiedRoutesOnly));
    let schematics = catalogue();
    let inputs = Inputs {
        detail: &bare,
        schematics: &schematics,
        state_at: t0(),
        now: t0(),
        horizon_end: t0() + 14 * DAY,
        expected_pins: bare.pins.len() as i64,
    };
    assert_eq!(units_to_sustain(&inputs, 10, SUPERCONDUCTORS, 1), None);

    // A route whose hop has no reported link carries nothing.
    let mut unlinked = shared_buffer(1, 30, 0);
    unlinked.links.retain(|l| *l != link(1, 10));
    let forecast = run(&unlinked, t0(), t0(), 14);
    assert_eq!(forecast.route_status, RouteStatus::Indeterminate);
    assert!(forecast.issues.contains(&Issue::new(
        IssueKind::UnverifiedRoute,
        ADVANCED,
        SUPERCONDUCTORS
    )));
    assert!(of(&forecast, StallKind::InputStarvation).is_empty());

    // A route through a waypoint needs every hop linked.
    let mut waypoint = shared_buffer(1, 30, 0);
    waypoint.links.retain(|l| *l != link(1, 10));
    for r in &mut waypoint.routes {
        r.waypoints = vec![2];
    }
    let forecast = run(&waypoint, t0(), t0(), 14);
    assert_eq!(forecast.route_status, RouteStatus::Verified);
    assert_eq!(
        of(&forecast, StallKind::InputStarvation)[0].cycles,
        Some((3, 3))
    );

    // A route to a pin the snapshot does not contain, a route with
    // no commodity, and a storage-to-storage route are all reported.
    let mut odd = shared_buffer(1, 30, 50);
    odd.routes.push(route(1, 99, SUPERCONDUCTORS));
    odd.routes.push(route(1, 10, 0));
    odd.routes.push(route(2, 1, SUPERCONDUCTORS));
    let forecast = run(&odd, t0(), t0(), 14);
    assert_eq!(forecast.route_status, RouteStatus::Indeterminate);
    assert!(forecast
        .issues
        .contains(&Issue::new(IssueKind::UnverifiedRoute, 0, SUPERCONDUCTORS)));
    assert!(forecast
        .issues
        .contains(&Issue::new(IssueKind::UnverifiedRoute, ADVANCED, 0)));
    assert!(forecast.issues.contains(&Issue::new(
        IssueKind::UnsupportedRoute,
        LAUNCHPAD,
        SUPERCONDUCTORS
    )));
    // The verified route still runs its three cycles and the
    // storage-to-storage route moved nothing into the launchpad.
    assert_eq!(
        of(&forecast, StallKind::InputStarvation)[0].cycles,
        Some((3, 3))
    );
}

#[test]
fn colony_intervention_two_factories_sharing_a_launchpad_get_bounds() {
    let forecast = run(&shared_buffer(2, 50, 0), t0(), t0(), 14);
    assert!(forecast.issues.is_empty(), "{:?}", forecast.issues);
    assert_eq!(forecast.route_status, RouteStatus::Contended);
    assert!(forecast.assumptions.contains(&Assumption::PriorityBounds));
    // The two factories are interchangeable, so one run gives both
    // places in the order of service.
    assert_eq!(forecast.runs, 1);
    let starved = of(&forecast, StallKind::InputStarvation);
    assert_eq!(starved.len(), 2);
    // 50 units feed five cycles in total. Whichever factory is
    // served last gets two and stalls at the second hour; the
    // other gets three and stalls at the third. ESI does not say
    // which is which.
    for warning in &starved {
        assert_eq!(
            warning.window,
            Window::Between {
                earliest: t0() + 2 * HOUR,
                latest: Some(t0() + 3 * HOUR)
            }
        );
        assert_eq!(warning.cycles, Some((2, 3)));
        assert_eq!(warning.basis, Basis::Observed);
    }
    // The colony's first stall is certain even though its victim
    // is not.
    assert_eq!(forecast.first_stall, Some(Window::Exact(t0() + 2 * HOUR)));
    // Both pins coalesce into one row.
    let groups = forecast.groups();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].count, 2);

    // Enough stock for both through the horizon: no bound needed.
    let ample = run(&shared_buffer(2, 10_000, 0), t0(), t0(), 14);
    assert_eq!(ample.route_status, RouteStatus::Verified);
    assert!(ample.warnings.is_empty());

    // One order starves inside the horizon and the other does not:
    // the latest bound is left open instead of invented.
    let edge = run(&shared_buffer(2, 250, 0), t0(), t0(), 0);
    assert!(edge.warnings.is_empty());
    let schematics = catalogue();
    let detail = shared_buffer(2, 50, 0);
    let open = super::forecast(
        &Inputs {
            detail: &detail,
            schematics: &schematics,
            state_at: t0(),
            now: t0(),
            horizon_end: t0() + 2 * HOUR,
            expected_pins: detail.pins.len() as i64,
        },
        &[],
    );
    for warning in of(&open, StallKind::InputStarvation) {
        assert_eq!(
            warning.window,
            Window::Between {
                earliest: t0() + 2 * HOUR,
                latest: None
            }
        );
    }
}

fn overflowing() -> (PlanetColonyDetail, Program) {
    let program = Program {
        qty: 6000,
        cycle: HOUR,
        install: t0(),
        expiry: t0() + 14 * DAY,
    };
    let detail = PlanetColonyDetail {
        // 8,000 of the launchpad's 10,000 cubic metres are taken.
        pins: vec![
            store(1, LAUNCHPAD, &[(AQUEOUS, 1_600_000)]),
            extractor(2, AQUEOUS, program.qty, program.install, program.expiry),
        ],
        links: vec![link(1, 2)],
        routes: vec![route(2, 1, AQUEOUS)],
    };
    (detail, program)
}

/// End of the first cycle whose yield no longer fits `room` units.
fn overflow_time(program: &Program, mut room: i64, from_cycle: i64) -> i64 {
    let mut cycle = from_cycle;
    loop {
        room -= program.yield_at(cycle);
        if room < 0 {
            return program.install + (cycle + 1) * program.cycle;
        }
        cycle += 1;
    }
}

#[test]
fn colony_intervention_launchpad_overflows_before_extractor_expiry() {
    let (detail, program) = overflowing();
    let forecast = run(&detail, t0(), t0(), 14);
    assert!(forecast.issues.is_empty(), "{:?}", forecast.issues);
    let overflow = of(&forecast, StallKind::OutputOverflow);
    assert_eq!(overflow.len(), 1);
    let warning = overflow[0];
    let expected = overflow_time(&program, 400_000, 0);
    assert_eq!(warning.window, Window::Exact(expected));
    assert!(expected < program.expiry, "overflow precedes expiry");
    assert!(expected > t0() + 10 * HOUR && expected < t0() + 3 * DAY);
    assert_eq!(warning.pin_type_id, LAUNCHPAD);
    assert_eq!(warning.commodity, AQUEOUS);
    assert_eq!(warning.kind.transfer(), Transfer::Export);
    // Only the modeled yield fills the pad; the stock alone never does.
    assert_eq!(warning.basis, Basis::Modeled);
    assert_eq!(
        warning.target,
        Some(Target {
            pin_id: 1,
            pin_type_id: LAUNCHPAD,
            commodity: AQUEOUS
        })
    );
    // The expiry is its own, later, separately labelled warning.
    let expiry = of(&forecast, StallKind::ExtractorExpiry);
    assert_eq!(expiry.len(), 1);
    assert_eq!(expiry[0].window, Window::Exact(program.expiry));
    assert_eq!(forecast.first_stall, Some(Window::Exact(expected)));
    assert_eq!(forecast.warnings[0].kind, StallKind::OutputOverflow);

    // A pickup of everything on the pad buys the room back.
    let schematics = catalogue();
    let inputs = Inputs {
        detail: &detail,
        schematics: &schematics,
        state_at: t0(),
        now: t0(),
        horizon_end: t0() + 14 * DAY,
        expected_pins: detail.pins.len() as i64,
    };
    let emptied = forecast_with(&inputs, 1, AQUEOUS, i64::MIN);
    assert_eq!(emptied.moved, vec![-1_600_000]);
    // An empty pad outlasts the program: the overflow is gone and
    // only the expiry remains.
    assert!(overflow_time(&program, 2_000_000, 0) > program.expiry);
    assert!(of(&emptied, StallKind::OutputOverflow).is_empty());
    assert_eq!(emptied.first_stall, None);
    assert_eq!(of(&emptied, StallKind::ExtractorExpiry).len(), 1);
    // A partial pickup of 100,000 units delays it instead.
    let partial = forecast_with(&inputs, 1, AQUEOUS, -100_000);
    assert_eq!(partial.moved, vec![-100_000]);
    let later = of(&partial, StallKind::OutputOverflow);
    assert_eq!(
        later[0].window,
        Window::Exact(overflow_time(&program, 500_000, 0))
    );
    assert!(later[0].window.earliest() > expected);
}

#[test]
fn colony_intervention_already_expired_extractor() {
    let expired = t0() - DAY;
    let detail = PlanetColonyDetail {
        pins: vec![
            store(1, LAUNCHPAD, &[(AQUEOUS, 9000)]),
            extractor(2, AQUEOUS, 2000, t0() - 3 * DAY, expired),
            factory(4, BASIC, 121),
        ],
        links: vec![link(1, 2), link(1, 4)],
        routes: vec![
            route(2, 1, AQUEOUS),
            route(1, 4, AQUEOUS),
            route(4, 1, WATER),
        ],
    };
    let forecast = run(&detail, t0(), t0(), 14);
    assert!(forecast.issues.is_empty(), "{:?}", forecast.issues);
    let expiry = of(&forecast, StallKind::ExtractorExpiry);
    assert_eq!(expiry.len(), 1);
    assert_eq!(expiry[0].window, Window::Exact(expired));
    assert_eq!(expiry[0].commodity, AQUEOUS);
    // Nothing more is extracted, so the factory runs the observed
    // 9,000 units down in three half-hour cycles.
    let starved = of(&forecast, StallKind::InputStarvation);
    assert_eq!(starved.len(), 1);
    assert_eq!(starved[0].window, Window::Exact(t0() + 3 * HOUR / 2));
    assert_eq!(starved[0].cycles, Some((3, 3)));
    assert_eq!(starved[0].basis, Basis::Observed);
    // With two days per visit, one overdue visit covers the dead
    // program and the coming starvation.
    let visits = forecast.visits(t0(), 2 * DAY);
    assert_eq!(visits.len(), 1);
    assert_eq!(visits[0].due, 2);
    assert!(visits[0].overdue);
    assert_eq!(visits[0].window, Window::Exact(expired));
    assert_eq!(visits[0].cause, StallKind::ExtractorExpiry);
    // With one day per visit the starvation is 25.5 hours after the
    // expiry, so it is a visit of its own and still ahead.
    let visits = forecast.visits(t0(), DAY);
    assert_eq!(visits.len(), 2);
    assert_eq!((visits[0].due, visits[0].overdue), (1, true));
    assert_eq!(visits[1].cause, StallKind::InputStarvation);
    assert_eq!(visits[1].at(), t0() + 3 * HOUR / 2);
    assert!(!visits[1].overdue);

    // A factory already idle when the snapshot is read reports the
    // time it went idle, not the time Vardis looked.
    let later = run(&detail, t0(), t0() + 6 * HOUR, 14);
    let starved = of(&later, StallKind::InputStarvation);
    assert_eq!(starved[0].window, Window::Exact(t0() + 3 * HOUR / 2));
    assert_eq!(starved[0].cycles, Some((0, 0)));

    // An extractor whose program fields are missing is reported,
    // not given a guessed yield.
    let mut partial = detail.clone();
    partial.pins[1]
        .extractor_details
        .as_mut()
        .expect("extractor")
        .qty_per_cycle = None;
    let forecast = run(&partial, t0(), t0(), 14);
    assert_eq!(forecast.route_status, RouteStatus::Indeterminate);
    assert!(forecast.issues.contains(&Issue::new(
        IssueKind::ExtractorProgramUnknown,
        EXTRACTOR,
        AQUEOUS
    )));
    assert!(of(&forecast, StallKind::ExtractorExpiry).is_empty());
}

fn planetary(detail: PlanetColonyDetail, last_update: i64) -> LoadState<PlanetaryData> {
    LoadState::Ready(PlanetaryData {
        colonies: Ok(vec![PlanetColony {
            planet_id: 40,
            last_update: stamp(last_update),
            num_pins: detail.pins.len() as i64,
            ..Default::default()
        }]),
        detail: Some(SelectedColonyDetail {
            selection: PlanetSelection {
                character_id: 7,
                planet_id: 40,
            },
            result: Ok(detail),
        }),
    })
}

#[test]
fn colony_intervention_customs_import_between_snapshots_clears_the_alert() {
    let schematics = catalogue();
    let mut forecasts = ColonyForecasts::default();
    let before = planetary(shared_buffer(1, 30, 0), t0());
    assert!(forecasts.sync(&before, Some(7), Some(40), Some(&schematics), t0()));
    // Unchanged snapshot, same clock: nothing to recompute.
    assert!(!forecasts.sync(&before, Some(7), Some(40), Some(&schematics), t0() + 60));
    let entry = forecasts.current(Some(7), Some(40)).expect("forecast");
    assert_eq!(entry.state_at, t0());
    assert_eq!(entry.observed_at, t0());
    assert_eq!(entry.forecast.warnings.len(), 1);
    assert_eq!(
        forecasts.visit_summary(7, 40, t0()),
        Some(VisitSummary {
            planet_id: 40,
            visits: vec![Visit {
                window: Window::Exact(t0() + 3 * HOUR),
                cause: StallKind::InputStarvation,
                cutoff: t0() + 3 * HOUR + DAY,
                due: 1,
                overdue: false,
            }],
            observed_at: t0(),
            horizon_end: t0() + 14 * DAY,
        })
    );
    // Another pilot or planet never sees this colony's forecast.
    assert!(forecasts.current(Some(8), Some(40)).is_none());
    assert!(forecasts.current(Some(7), Some(41)).is_none());
    assert_eq!(forecasts.visit_summary(8, 40, t0()), None);

    // The pilot imports 4,000 units through the customs office. The
    // next ESI read shows them on the launchpad with a newer colony
    // update time, and the alert is gone without any dismissal.
    let seen = t0() + HOUR;
    let after = planetary(shared_buffer(1, 4_010, 0), seen);
    forecasts.observed(
        PlanetSelection {
            character_id: 7,
            planet_id: 40,
        },
        true,
        seen,
    );
    assert!(forecasts.sync(&after, Some(7), Some(40), Some(&schematics), seen));
    let entry = forecasts.current(Some(7), Some(40)).expect("forecast");
    assert_eq!(entry.state_at, seen);
    assert_eq!(entry.observed_at, seen);
    assert!(
        entry.forecast.warnings.is_empty(),
        "{:?}",
        entry.forecast.warnings
    );
    // The summary is still dated and now lists no visit, which is
    // what withdraws the reminder.
    assert_eq!(
        forecasts
            .visit_summary(7, 40, seen)
            .map(|summary| summary.visits),
        Some(Vec::new())
    );

    // Losing the detail (pilot switch, failed read) drops the forecast.
    assert!(!forecasts.sync(&after, Some(8), Some(40), Some(&schematics), seen));
    assert!(forecasts.current(Some(7), Some(40)).is_none());
}

#[test]
fn colony_intervention_refill_preview_extends_the_operating_window() {
    let schematics = catalogue();
    let mut forecasts = ColonyForecasts::default();
    let colony = planetary(shared_buffer(1, 30, 0), t0());
    forecasts.sync(&colony, Some(7), Some(40), Some(&schematics), t0());
    let target = forecasts
        .current(Some(7), Some(40))
        .and_then(|e| e.forecast.warnings[0].target)
        .expect("import target");
    let subject = (StallKind::InputStarvation, 10);
    forecasts.preview = Some(Preview {
        subject,
        target,
        units: 20,
    });
    assert!(forecasts.sync(&colony, Some(7), Some(40), Some(&schematics), t0()));
    let entry = forecasts.current(Some(7), Some(40)).expect("forecast");
    let preview = entry.preview.as_ref().expect("preview");
    assert_eq!(preview.moved, 20);
    // The plain forecast is untouched; the preview sits beside it.
    assert_eq!(
        entry.forecast.first_stall,
        Some(Window::Exact(t0() + 3 * HOUR))
    );
    assert_eq!(
        preview.forecast.first_stall,
        Some(Window::Exact(t0() + 5 * HOUR))
    );
    // A preview never feeds the reminder summary.
    assert_eq!(
        forecasts
            .visit_summary(7, 40, t0())
            .map(|summary| summary.visits[0].window),
        Some(Window::Exact(t0() + 3 * HOUR))
    );
    // An import larger than the launchpad's free space is clamped:
    // 10,000 cubic metres hold 13,333 Superconductors, 30 are there.
    forecasts.preview = Some(Preview {
        subject,
        target,
        units: 1_000_000,
    });
    forecasts.sync(&colony, Some(7), Some(40), Some(&schematics), t0());
    let entry = forecasts.current(Some(7), Some(40)).expect("forecast");
    assert_eq!(entry.preview.as_ref().expect("preview").moved, 13_303);
}

#[test]
fn colony_intervention_stale_or_indeterminate_observation_gives_no_reminder_time() {
    let schematics = catalogue();
    let mut forecasts = ColonyForecasts::default();
    // Enough stock that the stall is still ahead three days on.
    let colony = planetary(shared_buffer(1, 1_000, 0), t0());
    forecasts.sync(&colony, Some(7), Some(40), Some(&schematics), t0());
    let fresh = t0() + TRUSTED_OBSERVATION_SECS;
    assert!(forecasts.visit_summary(7, 40, fresh).is_some());
    assert!(forecasts
        .current(Some(7), Some(40))
        .expect("entry")
        .trusted(fresh));
    // One second past the trusted span, the same forecast stops
    // offering a reminder time. It is still shown, labelled stale.
    assert_eq!(forecasts.visit_summary(7, 40, fresh + 1), None);
    assert!(!forecasts
        .current(Some(7), Some(40))
        .expect("entry")
        .trusted(fresh + 1));
    // A clock that runs backwards is not trusted either.
    assert_eq!(forecasts.visit_summary(7, 40, t0() - 1), None);

    // A failed read forgets the sighting; the next good read stamps anew.
    let selection = PlanetSelection {
        character_id: 7,
        planet_id: 40,
    };
    forecasts.observed(selection, false, fresh);
    forecasts.sync(&colony, Some(7), Some(40), Some(&schematics), fresh + 10);
    assert_eq!(
        forecasts.current(Some(7), Some(40)).map(|e| e.observed_at),
        Some(fresh + 10)
    );

    // Routes that cannot be verified never produce a reminder time,
    // however fresh the observation.
    let mut odd = shared_buffer(1, 30, 0);
    odd.routes.push(route(1, 99, SUPERCONDUCTORS));
    let mut forecasts = ColonyForecasts::default();
    let colony = planetary(odd, t0());
    forecasts.sync(&colony, Some(7), Some(40), Some(&schematics), t0());
    let entry = forecasts.current(Some(7), Some(40)).expect("entry");
    assert_eq!(entry.forecast.route_status, RouteStatus::Indeterminate);
    assert!(entry.forecast.first_stall.is_some());
    assert_eq!(forecasts.visit_summary(7, 40, t0()), None);

    // No colony update time, no schematics, or a failed detail: no forecast.
    let mut undated = planetary(shared_buffer(1, 30, 0), t0());
    if let LoadState::Ready(bundle) = &mut undated {
        bundle.colonies = Ok(vec![PlanetColony {
            planet_id: 40,
            ..Default::default()
        }]);
    }
    let mut forecasts = ColonyForecasts::default();
    assert!(!forecasts.sync(&undated, Some(7), Some(40), Some(&schematics), t0()));
    assert!(forecasts.current(Some(7), Some(40)).is_none());
    let colony = planetary(shared_buffer(1, 30, 0), t0());
    assert!(!forecasts.sync(&colony, Some(7), Some(40), None, t0()));
    assert!(forecasts.current(Some(7), Some(40)).is_none());
}

#[test]
fn colony_intervention_visit_coalesces_warnings_within_one_interval() {
    let (mut detail, program) = overflowing();
    // Add a factory line on the same planet that starves in 3 hours.
    detail
        .pins
        .push(store(5, STORAGE, &[(SUPERCONDUCTORS, 30)]));
    detail.pins.push(factory(6, ADVANCED, ASSEMBLY));
    detail.links.push(link(5, 6));
    detail.routes.push(route(5, 6, SUPERCONDUCTORS));
    detail.routes.push(route(6, 5, WATER));
    let forecast = run(&detail, t0(), t0(), 14);
    assert_eq!(forecast.warnings.len(), 3);
    let overflow = overflow_time(&program, 400_000, 0);
    assert!(overflow > t0() + 4 * HOUR && overflow < t0() + 2 * DAY);
    // Two days per visit: the starvation and the overflow share the
    // first visit; the expiry two weeks out is a visit of its own.
    let visits = forecast.visits(t0(), 2 * DAY);
    assert_eq!(visits.len(), 2);
    assert_eq!(visits[0].window, Window::Exact(t0() + 3 * HOUR));
    assert_eq!(visits[0].cause, StallKind::InputStarvation);
    assert_eq!((visits[0].due, visits[0].overdue), (2, false));
    assert!(visits[0].covers(overflow) && !visits[0].covers(program.expiry));
    assert_eq!(visits[1].cause, StallKind::ExtractorExpiry);
    assert_eq!((visits[1].at(), visits[1].due), (program.expiry, 1));
    // One hour per visit: every warning is its own visit.
    assert_eq!(forecast.visits(t0(), HOUR).len(), 3);
    // Fifteen days per visit: one visit covers all three.
    let visits = forecast.visits(t0(), 15 * DAY);
    assert_eq!((visits.len(), visits[0].due), (1, 3));
    // Visits depend on the colony, not the clock: five hours on,
    // the same colony has the same visits, the first now overdue.
    let later = run(&detail, t0(), t0() + 5 * HOUR, 14).visits(t0() + 5 * HOUR, 2 * DAY);
    assert_eq!(later.len(), 2);
    assert_eq!(later[0].window, Window::Exact(t0() + 3 * HOUR));
    assert_eq!((later[0].due, later[0].overdue), (2, true));
    assert_eq!(later[1].at(), program.expiry);
}

/// Two pairs of unlike factories on one launchpad: each pair
/// shares ten units of its input, enough for one of the two. The
/// winner of a pair either makes one 50 cubic metre unit or one
/// small one, and the pad has room only for small ones. `ids` are
/// the pin ids of the bulk and small factory of each pair.
fn two_contended_pairs(ids: [i64; 4]) -> PlanetColonyDetail {
    let [bulk_a, small_a, bulk_b, small_b] = ids;
    let mut detail = PlanetColonyDetail {
        pins: vec![store(
            1,
            LAUNCHPAD,
            &[(SUPERCONDUCTORS, 10), (PLASMOIDS, 10), (WATER, 52_529)],
        )],
        ..Default::default()
    };
    for (pin, schematic, input, output) in [
        (bulk_a, BULK, SUPERCONDUCTORS, BROADCAST_NODE),
        (small_a, ASSEMBLY, SUPERCONDUCTORS, WATER),
        (bulk_b, BULK_B, PLASMOIDS, BROADCAST_NODE),
        (small_b, ASSEMBLY_B, PLASMOIDS, WATER),
    ] {
        detail.pins.push(factory(pin, ADVANCED, schematic));
        detail.links.push(link(1, pin));
        detail.routes.push(route(1, pin, input));
        detail.routes.push(route(pin, 1, output));
    }
    detail
}

/// One warning without its pin identity.
type Shape = (StallKind, i64, Option<String>, Window, Option<(u32, u32)>);

/// Warnings without pin identity, for comparing two numberings.
fn shape(forecast: &Forecast) -> Vec<Shape> {
    let mut rows: Vec<_> = forecast
        .warnings
        .iter()
        .map(|w| (w.kind, w.commodity, w.schematic.clone(), w.window, w.cycles))
        .collect();
    rows.sort();
    rows
}

#[test]
fn colony_intervention_joint_contention_bounds_do_not_depend_on_pin_numbering() {
    // The pad overflows after one hour unless both pairs happen to
    // serve their small factory first. Trying each factory only
    // first and last never reaches that joint order from one
    // numbering and starts on it from another.
    let bulk_first = run(&two_contended_pairs([10, 11, 12, 13]), t0(), t0(), 14);
    let small_first = run(&two_contended_pairs([11, 10, 13, 12]), t0(), t0(), 14);
    let mixed = run(&two_contended_pairs([13, 10, 11, 12]), t0(), t0(), 14);
    for forecast in [&bulk_first, &small_first, &mixed] {
        assert!(forecast.issues.is_empty(), "{:?}", forecast.issues);
        assert_eq!(forecast.route_status, RouteStatus::Contended);
        // Two pairs, two orders each: four joint orders, all run.
        assert_eq!(forecast.runs, 4);
        let overflow = of(forecast, StallKind::OutputOverflow);
        assert_eq!(overflow.len(), 1);
        assert_eq!(
            overflow[0].window,
            Window::Between {
                earliest: t0() + HOUR,
                latest: None
            }
        );
        assert_eq!(overflow[0].commodity, BROADCAST_NODE);
        // Each factory either loses its pair and is idle from the
        // start, or wins and runs dry after its one cycle.
        let starved = of(forecast, StallKind::InputStarvation);
        assert_eq!(starved.len(), 4);
        for warning in starved {
            assert_eq!(
                warning.window,
                Window::Between {
                    earliest: t0(),
                    latest: Some(t0() + HOUR)
                }
            );
            assert_eq!(warning.cycles, Some((0, 1)));
        }
        assert!(forecast.assumptions.contains(&Assumption::PriorityBounds));
    }
    assert_eq!(shape(&bulk_first), shape(&small_first));
    assert_eq!(shape(&bulk_first), shape(&mixed));
}

#[test]
fn colony_intervention_shared_buffer_orders_are_all_run_or_reported_unbounded() {
    // Eight identical factories on one buffer are interchangeable:
    // one run gives every place in the order, and each factory's
    // range covers all of them. 85 units feed eight cycles at once
    // and no ninth.
    let twins = run(&shared_buffer(8, 85, 0), t0(), t0(), 14);
    assert!(twins.issues.is_empty(), "{:?}", twins.issues);
    assert_eq!(twins.runs, 1);
    assert_eq!(twins.route_status, RouteStatus::Verified);
    let starved = of(&twins, StallKind::InputStarvation);
    assert_eq!(starved.len(), 8);
    assert!(starved
        .iter()
        .all(|w| w.window == Window::Exact(t0() + HOUR)));
    // 75 units leave one of the eight idle from the start, and ESI
    // does not say which: every factory gets the same range.
    let short = run(&shared_buffer(8, 75, 0), t0(), t0(), 14);
    assert_eq!(short.runs, 1);
    assert_eq!(short.route_status, RouteStatus::Contended);
    assert!(of(&short, StallKind::InputStarvation).iter().all(|w| {
        w.window
            == Window::Between {
                earliest: t0(),
                latest: Some(t0() + HOUR),
            }
    }));

    // Five factories that each start with a different part-filled
    // buffer are five classes: 120 orders, more than one forecast
    // runs. That is reported, not sampled.
    let mut unlike = shared_buffer(5, 30, 0);
    for (held, pin) in unlike.pins.iter_mut().skip(2).enumerate() {
        pin.contents = vec![PinContent {
            type_id: SUPERCONDUCTORS,
            amount: held as i64 + 1,
        }];
    }
    let forecast = run(&unlike, t0(), t0(), 14);
    assert_eq!(
        forecast.issues,
        vec![Issue::new(IssueKind::SharedBufferUnbounded, 0, 0)]
    );
    assert_eq!(forecast.route_status, RouteStatus::Indeterminate);
    assert_eq!(forecast.runs, 1);
}

/// One Ukomi factory fed from a launchpad, its three units per
/// cycle split between an empty storage pin and one with room for
/// exactly one more unit.
fn split_output(to_empty: f64, to_tight: f64) -> PlanetColonyDetail {
    PlanetColonyDetail {
        pins: vec![
            store(1, LAUNCHPAD, &[(OIL, 100), (SUPERCONDUCTORS, 100)]),
            factory(2, ADVANCED, UKOMI_SCHEMATIC),
            store(3, STORAGE, &[]),
            // 12,000 cubic metres less 4.16: one 3 cubic metre unit fits.
            store(4, STORAGE, &[(WATER, 63_136)]),
        ],
        links: vec![link(1, 2), link(2, 3), link(2, 4)],
        routes: vec![
            route(1, 2, OIL),
            route(1, 2, SUPERCONDUCTORS),
            routed(2, 3, UKOMI, to_empty),
            routed(2, 4, UKOMI, to_tight),
        ],
    }
}

#[test]
fn colony_intervention_split_output_follows_route_quantities() {
    // Two units to the empty pin and one to the tight pin: the
    // first cycle's one unit fits there, the second cycle's does
    // not. Nothing is diverted to the empty pin.
    let forecast = run(&split_output(2.0, 1.0), t0(), t0(), 14);
    assert!(forecast.issues.is_empty(), "{:?}", forecast.issues);
    let overflow = of(&forecast, StallKind::OutputOverflow);
    assert_eq!(overflow.len(), 1);
    assert_eq!(overflow[0].pin_id, 4);
    assert_eq!(overflow[0].commodity, UKOMI);
    assert_eq!(overflow[0].window, Window::Exact(t0() + 2 * HOUR));
    // The same routes with the amounts swapped send two units a
    // cycle to the tight pin, which refuses one after the first.
    let swapped = run(&split_output(1.0, 2.0), t0(), t0(), 14);
    let overflow = of(&swapped, StallKind::OutputOverflow);
    assert_eq!(overflow.len(), 1);
    assert_eq!(overflow[0].pin_id, 4);
    assert_eq!(overflow[0].window, Window::Exact(t0() + HOUR));
    // A full destination overflows at once.
    let mut full = split_output(2.0, 1.0);
    full.pins[3] = store(4, STORAGE, &[(WATER, 63_157)]);
    assert_eq!(
        of(&run(&full, t0(), t0(), 14), StallKind::OutputOverflow)[0].window,
        Window::Exact(t0() + HOUR)
    );
    // Amounts that do not add up to the three units made, or that
    // ESI did not report, are not guessed at.
    for (to_empty, to_tight) in [(1.0, 1.0), (0.0, 0.0), (3.0, 3.0)] {
        let forecast = run(&split_output(to_empty, to_tight), t0(), t0(), 14);
        assert_eq!(
            forecast.issues,
            vec![Issue::new(IssueKind::SplitNotModeled, ADVANCED, UKOMI)]
        );
        assert_eq!(forecast.route_status, RouteStatus::Indeterminate);
    }
    // A change in a route's quantity alone is a new colony state.
    assert_ne!(
        digest(&split_output(2.0, 1.0)),
        digest(&split_output(1.0, 2.0))
    );
}

#[test]
fn colony_intervention_split_input_follows_route_quantities() {
    // Ten Superconductors a cycle: six from the launchpad, four
    // from storage. Storage holds eight, so the third cycle cannot
    // be filled even though the launchpad still holds plenty.
    let split = |from_pad: f64, from_storage: f64| PlanetColonyDetail {
        pins: vec![
            store(1, LAUNCHPAD, &[(SUPERCONDUCTORS, 100)]),
            store(2, STORAGE, &[(SUPERCONDUCTORS, 8)]),
            factory(3, ADVANCED, ASSEMBLY),
        ],
        links: vec![link(1, 3), link(2, 3)],
        routes: vec![
            routed(1, 3, SUPERCONDUCTORS, from_pad),
            routed(2, 3, SUPERCONDUCTORS, from_storage),
            route(3, 1, WATER),
        ],
    };
    let forecast = run(&split(6.0, 4.0), t0(), t0(), 14);
    assert!(forecast.issues.is_empty(), "{:?}", forecast.issues);
    let starved = of(&forecast, StallKind::InputStarvation);
    assert_eq!(starved.len(), 1);
    assert_eq!(starved[0].window, Window::Exact(t0() + 2 * HOUR));
    assert_eq!(starved[0].cycles, Some((2, 2)));
    // Swapped, storage owes six a cycle and covers only one cycle.
    let swapped = run(&split(4.0, 6.0), t0(), t0(), 14);
    assert_eq!(
        of(&swapped, StallKind::InputStarvation)[0].window,
        Window::Exact(t0() + HOUR)
    );
    // Without amounts the split is reported, not guessed.
    let unknown = run(&split(0.0, 0.0), t0(), t0(), 14);
    assert_eq!(
        unknown.issues,
        vec![Issue::new(
            IssueKind::SplitNotModeled,
            ADVANCED,
            SUPERCONDUCTORS
        )]
    );
}

#[test]
fn colony_intervention_incomplete_detail_is_never_reported_as_verified() {
    let schematics = catalogue();
    let listed = |detail: PlanetColonyDetail, num_pins: i64| {
        let mut colony = planetary(detail, t0());
        if let LoadState::Ready(bundle) = &mut colony {
            if let Ok(colonies) = &mut bundle.colonies {
                colonies[0].num_pins = num_pins;
            }
        }
        colony
    };
    // The summary lists six pins and the detail returned none.
    let mut forecasts = ColonyForecasts::default();
    let empty = listed(PlanetColonyDetail::default(), 6);
    assert!(forecasts.sync(&empty, Some(7), Some(40), Some(&schematics), t0()));
    let entry = forecasts.current(Some(7), Some(40)).expect("entry");
    assert_eq!(entry.forecast.route_status, RouteStatus::Incomplete);
    assert_eq!(
        entry.forecast.issues,
        vec![Issue::new(IssueKind::IncompleteDetail, 0, 0)]
    );
    assert_eq!(
        (entry.forecast.pins_returned, entry.forecast.pins_expected),
        (0, 6)
    );
    assert_eq!(entry.visits(t0(), 24), Err(Undated::Incomplete));
    assert_eq!(forecasts.visit_summary(7, 40, t0()), None);

    // Three of six: the starvation the partial detail shows is
    // listed, but it dates no visit and no reminder.
    let mut forecasts = ColonyForecasts::default();
    let partial = listed(shared_buffer(1, 30, 0), 6);
    forecasts.sync(&partial, Some(7), Some(40), Some(&schematics), t0());
    let entry = forecasts.current(Some(7), Some(40)).expect("entry");
    assert_eq!(entry.forecast.route_status, RouteStatus::Incomplete);
    assert_eq!(
        (entry.forecast.pins_returned, entry.forecast.pins_expected),
        (3, 6)
    );
    assert_eq!(entry.forecast.warnings.len(), 1);
    assert_eq!(entry.visits(t0(), 24), Err(Undated::Incomplete));
    assert_eq!(forecasts.visit_summary(7, 40, t0()), None);

    // More pins than listed is the wrong colony state as well, and
    // so is a summary that lists none.
    for num_pins in [2, 0] {
        let mut forecasts = ColonyForecasts::default();
        let colony = listed(shared_buffer(1, 30, 0), num_pins);
        forecasts.sync(&colony, Some(7), Some(40), Some(&schematics), t0());
        assert_eq!(forecasts.visit_summary(7, 40, t0()), None);
    }
    // The matching count is trusted, and a changed count alone
    // recomputes the forecast.
    let mut forecasts = ColonyForecasts::default();
    forecasts.sync(&partial, Some(7), Some(40), Some(&schematics), t0());
    let whole = listed(shared_buffer(1, 30, 0), 3);
    assert!(forecasts.sync(&whole, Some(7), Some(40), Some(&schematics), t0()));
    assert!(forecasts.visit_summary(7, 40, t0()).is_some());
}

#[test]
fn colony_intervention_unchanged_full_storage_keeps_its_first_overflow_time() {
    // A launchpad with room for less than one cycle, and an
    // extractor delivering into it every hour.
    let program = Program {
        qty: 6000,
        cycle: HOUR,
        install: t0(),
        expiry: t0() + 14 * DAY,
    };
    let detail = PlanetColonyDetail {
        pins: vec![
            store(1, LAUNCHPAD, &[(AQUEOUS, 1_999_000)]),
            extractor(2, AQUEOUS, program.qty, program.install, program.expiry),
        ],
        links: vec![link(1, 2)],
        routes: vec![route(2, 1, AQUEOUS)],
    };
    assert!(program.yield_at(0) > 1_000);
    let first = t0() + HOUR;
    // Every later cycle is refused as well. The reported time stays
    // the first refusal as the clock moves on, so a reminder for it
    // is not re-armed each hour.
    for hours in [0, 1, 2, 3, 30] {
        let now = t0() + hours * HOUR + 60;
        let forecast = run(&detail, t0(), now, 14);
        let overflow = of(&forecast, StallKind::OutputOverflow);
        assert_eq!(overflow.len(), 1, "after {hours} h");
        assert_eq!(overflow[0].window, Window::Exact(first), "after {hours} h");
        assert_eq!(forecast.visits(now, DAY)[0].at(), first);
    }
    // A pickup large enough for the next delivery to fit ends that
    // run. The pad then overflows again later, which is a new event
    // with its own time.
    let schematics = catalogue();
    let now = t0() + 3 * HOUR + 60;
    let emptied = forecast_with(
        &Inputs {
            detail: &detail,
            schematics: &schematics,
            state_at: t0(),
            now,
            horizon_end: now + 14 * DAY,
            expected_pins: 2,
        },
        1,
        AQUEOUS,
        -100_000,
    );
    assert_eq!(emptied.moved, vec![-100_000]);
    let again = of(&emptied, StallKind::OutputOverflow)[0].window;
    assert!(
        matches!(again, Window::Exact(at) if at > now + HOUR),
        "{again:?}"
    );
}

#[test]
fn colony_intervention_future_snapshot_is_flagged_and_never_panics() {
    let detail = shared_buffer(1, 30, 0);
    // The colony's update is stamped fifteen days ahead of the
    // clock, past a fourteen-day horizon.
    let forecast = run(&detail, t0() + 15 * DAY, t0(), 14);
    assert_eq!(forecast.route_status, RouteStatus::Incomplete);
    assert!(forecast
        .issues
        .contains(&Issue::new(IssueKind::FutureSnapshot, 0, 0)));
    // The run starts from the clock and its span is never negative.
    assert_eq!(forecast.state_at, t0());
    assert_eq!(forecast.watch_from, t0());
    assert!(forecast.horizon_end >= forecast.watch_from);
    // A horizon that ends before the clock is clamped the same way.
    let schematics = catalogue();
    let backwards = super::forecast(
        &Inputs {
            detail: &detail,
            schematics: &schematics,
            state_at: t0(),
            now: t0(),
            horizon_end: t0() - DAY,
            expected_pins: 3,
        },
        &[],
    );
    assert_eq!(backwards.horizon_end, t0());
    // A few minutes of clock skew is not a future snapshot.
    let skew = run(&detail, t0() + 120, t0(), 14);
    assert!(skew.issues.is_empty(), "{:?}", skew.issues);
    assert_eq!(skew.route_status, RouteStatus::Verified);

    // Through the cache: no visit and no reminder time.
    let mut forecasts = ColonyForecasts::default();
    let colony = planetary(detail, t0() + 15 * DAY);
    forecasts.sync(&colony, Some(7), Some(40), Some(&schematics), t0());
    let entry = forecasts.current(Some(7), Some(40)).expect("entry");
    assert_eq!(entry.state_at, t0());
    assert_eq!(entry.visits(t0(), 24), Err(Undated::Incomplete));
    assert_eq!(forecasts.visit_summary(7, 40, t0()), None);
    // A read stamped after the clock is not trusted either.
    forecasts.observed(entry_selection(), true, t0() + DAY);
    forecasts.sync(&colony, Some(7), Some(40), Some(&schematics), t0());
    assert_eq!(
        forecasts
            .current(Some(7), Some(40))
            .expect("entry")
            .visits(t0(), 24),
        Err(Undated::Stale)
    );
}

fn entry_selection() -> PlanetSelection {
    PlanetSelection {
        character_id: 7,
        planet_id: 40,
    }
}

#[test]
fn colony_intervention_extractor_yield_follows_the_reference_curve() {
    let program = |qty: i64, cycle: i64| Program {
        qty,
        cycle,
        install: t0(),
        expiry: t0() + 14 * DAY,
    };
    // Reference values computed independently from the published
    // curve: width * qty / (1 + 0.012 t) * (1 + 0.8 * max(0, mean
    // of three cosines)), truncated.
    assert_eq!(program(1000, HOUR).yield_at(0), 6337);
    assert_eq!(program(1000, HOUR).yield_at(10), 2659);
    assert_eq!(program(6000, HOUR).yield_at(0), 29_236);
    assert_eq!(program(6000, HOUR).yield_at(100), 5134);
    assert_eq!(program(2500, HOUR / 2).yield_at(7), 4237);
    // No cycle starts unless it can finish before expiry, and the
    // product of a cycle lands at its end.
    let short = Program {
        qty: 1000,
        cycle: HOUR,
        install: t0(),
        expiry: t0() + 2 * HOUR + 1800,
    };
    let detail = PlanetColonyDetail {
        pins: vec![
            store(1, LAUNCHPAD, &[]),
            extractor(2, AQUEOUS, short.qty, short.install, short.expiry),
            factory(4, BASIC, 121),
        ],
        links: vec![link(1, 2), link(1, 4)],
        routes: vec![
            route(2, 1, AQUEOUS),
            route(1, 4, AQUEOUS),
            route(4, 1, WATER),
        ],
    };
    // Two full cycles deliver 6,337 + 3,740 units: three factory
    // cycles of 3,000, the first starting when the first hour ends.
    assert_eq!(short.yield_at(1), 3740);
    let forecast = run(&detail, t0(), t0(), 14);
    let starved = of(&forecast, StallKind::InputStarvation);
    // Idle from the snapshot until the first delivery.
    assert_eq!(starved[0].window, Window::Exact(t0()));
    let after_first = run(&detail, t0(), t0() + HOUR, 14);
    let starved = of(&after_first, StallKind::InputStarvation);
    assert_eq!(starved[0].cycles, Some((3, 3)));
    assert_eq!(starved[0].window, Window::Exact(t0() + 5 * HOUR / 2));
}

/// Deterministic generator for the property sweep below.
struct Lcg(u64);
impl Lcg {
    fn below(&mut self, bound: i64) -> i64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % bound as u64) as i64
    }
}

#[test]
fn colony_intervention_property_bounds_hold_and_unrouted_stock_is_never_used() {
    let mut rng = Lcg(694);
    for case in 0..300 {
        let factories = 1 + rng.below(4);
        let stock = rng.below(400);
        let hidden = rng.below(5_000);
        let extra = 1 + rng.below(200);
        let plain = run(&shared_buffer(factories, stock, 0), t0(), t0(), 3);
        let label = format!("case {case}: factories={factories} stock={stock}");

        // Stock in a linked but unrouted pin changes nothing.
        let with_hidden = run(&shared_buffer(factories, stock, hidden), t0(), t0(), 3);
        assert_eq!(plain, with_hidden, "{label} hidden={hidden}");

        let starved = of(&plain, StallKind::InputStarvation);
        let total_cycles = (stock / 10) as u32;
        let mut earliest_seen = None;
        for warning in &starved {
            let earliest = warning.window.earliest();
            if let Some(latest) = warning.window.latest() {
                assert!(earliest <= latest, "{label}");
            }
            let (low, high) = warning.cycles.expect("cycles");
            assert!(low <= high, "{label}");
            // No factory runs more cycles than the routed stock holds.
            assert!(high <= total_cycles, "{label}");
            // A factory stalls exactly when its cycles run out.
            assert_eq!(earliest, t0() + i64::from(low) * HOUR, "{label}");
            earliest_seen = Some(earliest_seen.map_or(earliest, |e: i64| e.min(earliest)));
            assert_eq!(warning.basis, Basis::Observed, "{label}");
        }
        // The colony's first stall is the earliest factory bound.
        assert_eq!(
            plain.first_stall.map(Window::earliest),
            earliest_seen,
            "{label}"
        );
        if factories == 1 {
            assert_eq!(plain.route_status, RouteStatus::Verified, "{label}");
            assert_eq!(starved[0].cycles, Some((total_cycles, total_cycles)));
        }

        // More routed stock never makes any bound earlier.
        let richer = run(&shared_buffer(factories, stock + extra, 0), t0(), t0(), 3);
        for warning in of(&richer, StallKind::InputStarvation) {
            let before = starved
                .iter()
                .find(|w| w.pin_id == warning.pin_id)
                .expect("same factory starved with less stock");
            assert!(
                warning.window.earliest() >= before.window.earliest(),
                "{label} extra={extra}"
            );
            if let (Some(after), Some(before)) = (warning.window.latest(), before.window.latest()) {
                assert!(after >= before, "{label} extra={extra}");
            }
        }
    }
}
