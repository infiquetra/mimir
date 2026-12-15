//! Colony forecast panel in the Planets view (#694): AccessKit
//! labels and Tier 1 snapshots for a healthy colony, a colony with
//! starvation and overflow warnings, and a colony whose routes are
//! ambiguous. Demo state only: no backends, no database, and the
//! demo clock (28 Nov 2026 12:00 UTC) so every time is stable.

use std::sync::Arc;

use crate::harness;
use egui_kittest::{
    kittest::{NodeT, Queryable},
    Harness,
};
use mimir::{
    app::state::{AppState, LoadState, PlanetSelection, PlanetaryData, SelectedColonyDetail},
    esi::models::{
        ExtractorDetails, PinContent, PlanetColony, PlanetColonyDetail, PlanetLink, PlanetPin,
        PlanetRoute,
    },
    names::{planet_schematics::PlanetSchematicsRef, resolver::NameResolver},
    storage::repositories::CharacterRow,
};

const PILOT: i64 = 910000001;
const PLANET: i64 = 700000001;
const SYSTEM: i64 = 30000142;

const LAUNCHPAD: i64 = 2256;
const STORAGE: i64 = 2562;
const FACTORY: i64 = 2480;
const EXTRACTOR: i64 = 3068;
const AQUEOUS: i64 = 2268;
const OIL: i64 = 3691;
const SUPERCONDUCTORS: i64 = 9838;
const UKOMI: i64 = 17136;
/// Bundled schematic: ten Synthetic Oil and ten Superconductors
/// in, three Ukomi Superconductors out, every hour.
const UKOMI_SCHEMATIC: i64 = 89;

#[derive(Clone, Copy, PartialEq)]
enum Scene {
    Healthy,
    Warning,
    Contended,
    Indeterminate,
}

struct Panel {
    state: AppState,
    resolver: NameResolver,
    schematics: Arc<PlanetSchematicsRef>,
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

fn factory(pin_id: i64) -> PlanetPin {
    PlanetPin {
        pin_id,
        type_id: FACTORY,
        schematic_id: Some(UKOMI_SCHEMATIC),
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
        ..Default::default()
    }
}

/// `factories` Ukomi factories fed from and emptying into one
/// launchpad holding `oil` and `superconductors`.
fn line(factories: i64, oil: i64, superconductors: i64) -> PlanetColonyDetail {
    let mut detail = PlanetColonyDetail {
        pins: vec![store(
            700000011,
            LAUNCHPAD,
            &[(OIL, oil), (SUPERCONDUCTORS, superconductors)],
        )],
        ..Default::default()
    };
    for pin in 700000021..700000021 + factories {
        detail.pins.push(factory(pin));
        detail.links.push(link(700000011, pin));
        detail.routes.push(route(700000011, pin, OIL));
        detail.routes.push(route(700000011, pin, SUPERCONDUCTORS));
        detail.routes.push(route(pin, 700000011, UKOMI));
    }
    detail
}

fn detail(scene: Scene) -> PlanetColonyDetail {
    match scene {
        // Two weeks of both inputs: nothing stalls inside the horizon.
        Scene::Healthy => line(1, 5_000, 5_000),
        Scene::Warning => {
            // Three hours of Synthetic Oil, and an extractor filling
            // a storage pin that is already 11,900 of 12,000 m3 full.
            let mut detail = line(1, 30, 5_000);
            detail
                .pins
                .push(store(700000031, STORAGE, &[(AQUEOUS, 2_380_000)]));
            detail.pins.push(PlanetPin {
                pin_id: 700000032,
                type_id: EXTRACTOR,
                install_time: "2026-11-28T11:00:00Z".into(),
                expiry_time: Some("2026-12-03T11:00:00Z".into()),
                extractor_details: Some(ExtractorDetails {
                    product_type_id: Some(AQUEOUS),
                    qty_per_cycle: Some(6000),
                    cycle_time: Some(3600),
                }),
                ..Default::default()
            });
            detail.links.push(link(700000031, 700000032));
            detail.routes.push(route(700000032, 700000031, AQUEOUS));
            detail
        }
        // Fifty of each input between two factories: five cycles in
        // total, and ESI does not say which factory gets the fifth.
        Scene::Contended => line(2, 50, 50),
        Scene::Indeterminate => {
            // The shared buffer again, plus a third factory with an
            // installed schematic but no routes, and a route whose
            // link ESI did not report.
            let mut detail = line(2, 50, 50);
            detail.pins.push(factory(700000041));
            detail.pins.push(store(700000042, STORAGE, &[(OIL, 900)]));
            detail.routes.push(route(700000042, 700000021, OIL));
            detail
        }
    }
}

fn panel(scene: Scene, size: (f32, f32)) -> Harness<'static, Panel> {
    let detail = detail(scene);
    let pins = detail.pins.len() as i64;
    panel_with(detail, "2026-11-28T12:00:00Z", pins, size)
}

/// The Planets view over one colony: its detail, the update time
/// on its summary row and the pin count that row lists.
fn panel_with(
    detail: PlanetColonyDetail,
    last_update: &str,
    num_pins: i64,
    size: (f32, f32),
) -> Harness<'static, Panel> {
    let mut state = AppState::new(true);
    state.characters = vec![CharacterRow {
        character_id: PILOT,
        name: "Nova Lyra".into(),
        ..Default::default()
    }];
    state.active_character_id = Some(PILOT);
    state.planetary_selected_planet_id = Some(PLANET);
    state.planetary = LoadState::Ready(PlanetaryData {
        colonies: Ok(vec![PlanetColony {
            planet_id: PLANET,
            planet_type: "temperate".into(),
            solar_system_id: SYSTEM,
            last_update: last_update.into(),
            upgrade_level: 4,
            num_pins,
        }]),
        detail: Some(SelectedColonyDetail {
            selection: PlanetSelection {
                character_id: PILOT,
                planet_id: PLANET,
            },
            result: Ok(detail),
        }),
    });
    let mut resolver = NameResolver::new();
    for (id, name) in [
        (SYSTEM, "Jita"),
        (LAUNCHPAD, "Temperate Launchpad"),
        (STORAGE, "Temperate Storage Facility"),
        (FACTORY, "Temperate Advanced Industry Facility"),
        (EXTRACTOR, "Temperate Extractor Control Unit"),
        (AQUEOUS, "Aqueous Liquids"),
        (OIL, "Synthetic Oil"),
        (SUPERCONDUCTORS, "Superconductors"),
        (UKOMI, "Ukomi Superconductors"),
    ] {
        resolver.insert(id, name.to_owned());
    }
    let schematics = PlanetSchematicsRef::shared_bundled().expect("bundled schematics");
    let mut harness = Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            |ui, panel: &mut Panel| {
                // The shell keeps the forecast current before each
                // paint; this harness stands in for that hook.
                let now = panel.state.now_utc().timestamp();
                let state = &mut panel.state;
                state.colony_forecast.sync(
                    &state.planetary,
                    state.active_character_id,
                    state.planetary_selected_planet_id,
                    Some(&panel.schematics),
                    now,
                );
                egui::ScrollArea::vertical().show(ui, |ui| {
                    mimir::ui::planets::show(
                        ui,
                        &mut panel.state,
                        &panel.resolver,
                        Some(&panel.schematics),
                    );
                });
            },
            Panel {
                state,
                resolver,
                schematics,
            },
        );
    harness.run_steps(3);
    harness
}

/// Every AccessKit label and label value in the frame.
fn texts(h: &Harness<'_, Panel>) -> Vec<String> {
    let mut out = Vec::new();
    for node in h.root().children_recursive() {
        let ak = node.accesskit_node();
        out.extend(ak.label());
        out.extend(ak.value());
    }
    out
}

fn assert_clean(h: &Harness<'_, Panel>, size: (f32, f32)) {
    h.check_accessibility();
    harness::check_paint_bounds(&h.output().shapes, size).unwrap();
    for text in texts(h)
        .into_iter()
        .chain(harness::painter_texts(&h.output().shapes))
    {
        assert!(
            !harness::contains_raw_eve_id(&text),
            "raw EVE id in {text:?}"
        );
        for id in ["700000", "910000001", "30000142"] {
            assert!(!text.contains(id), "identity {id} leaked in {text:?}");
        }
    }
}

#[test]
fn colony_forecast_healthy_colony_labels() {
    for size in harness::VIEWPORTS {
        let mut h = panel(Scene::Healthy, size);
        h.get_by_label("Colony forecast");
        // The planet is named by its system and type, never its id:
        // once in the colonies list and once beside the forecast.
        assert_eq!(h.query_all_by_label("Jita \u{2014} Temperate").count(), 2);
        h.get_by_label("Routes verified");
        h.get_by_label("No stall inside 14 days");
        h.get_by_label("Stall timeline \u{00b7} 0 marks from now to +14 d");
        h.get_by_label("Colony state 28 Nov 12:00 UTC \u{00b7} read 28 Nov 12:00 UTC");
        // Observed stock only: the snapshot and no-action assumptions.
        h.get_by_label("2 assumptions");
        assert!(h.query_by_label("Input starvation").is_none());
        assert!(h.query_by_label("Storage overflow").is_none());
        assert!(h.query_by_label("Preview").is_none());
        h.get_by_label("Forecast assumptions info").click();
        h.run_steps(3);
        h.get_by_label(
            "Contents are the last in-game colony update ESI reported. Later cycles are simulated.\n\
             No pickup, import or program restart happens before each time shown.",
        );
        assert_clean(&h, size);
    }
}

#[test]
fn colony_forecast_starvation_and_overflow_warning_labels_and_preview() {
    for size in harness::VIEWPORTS {
        let mut h = panel(Scene::Warning, size);
        h.get_by_label("Routes verified");
        // One visit covers the overflow and the starvation; the
        // extractor expiry five days out can wait for a later one.
        h.get_by_label("Visit by 28 Nov 13:00 UTC \u{00b7} 2 due within 24 h \u{00b7} 1 later");
        h.get_by_label("Stall timeline \u{00b7} 3 marks from now to +14 d");
        // Three kinds, each named, each with its transfer direction
        // and commodity.
        h.get_by_label("Storage overflow");
        h.get_by_label("Export Aqueous Liquids");
        h.get_by_label("Temperate Storage Facility has no room left");
        h.get_by_label("28 Nov 13:00 UTC");
        h.get_by_label("Input starvation");
        h.get_by_label("Import Synthetic Oil");
        h.get_by_label(
            "Temperate Advanced Industry Facility \u{00b7} Ukomi Superconductor \u{00b7} fed from Temperate Launchpad",
        );
        h.get_by_label("28 Nov 15:00 UTC");
        h.get_by_label("3 cycles left");
        h.get_by_label("Extractor expiry");
        h.get_by_label("Restart program \u{00b7} Aqueous Liquids");
        h.get_by_label("Temperate Extractor Control Unit");
        h.get_by_label("03 Dec 11:00 UTC");
        // The overflow rests on modeled extractor yield and says so;
        // the starvation rests on observed stock alone.
        assert_eq!(h.query_all_by_label("modeled yield").count(), 1);
        h.get_by_label("3 assumptions");
        assert_clean(&h, size);

        // Preview a day of Synthetic Oil: the stall moves a day out.
        h.get_by_label("Preview import of Synthetic Oil into Temperate Launchpad")
            .click();
        h.run_steps(3);
        h.get_by_label(
            "Import 240 \u{00d7} Synthetic Oil into Temperate Launchpad \u{00b7} 28 Nov 15:00 UTC moves to 29 Nov 15:00 UTC",
        );
        h.get_by_label("Preview units");
        // The plain forecast row is unchanged beside the preview.
        h.get_by_label("28 Nov 15:00 UTC");
        assert_clean(&h, size);
        h.get_by_label("Clear preview").click();
        h.run_steps(3);
        assert!(h.query_by_label("Clear preview").is_none());
        assert!(h.state().state.colony_forecast.preview.is_none());

        // A pickup preview empties the storage pin; the extractor
        // then ends before the pin fills again.
        h.get_by_label("Preview pickup of Aqueous Liquids from Temperate Storage Facility")
            .click();
        h.run_steps(3);
        h.get_by_label(
            "Pick up 2,380,000 \u{00d7} Aqueous Liquids from Temperate Storage Facility \u{00b7} 28 Nov 13:00 UTC moves past the horizon",
        );
        h.get_by_label("Clear preview").click();
        h.run_steps(3);

        // Horizon and visit interval are the pilot's choices.
        h.get_by_label("3 d").click();
        h.run_steps(3);
        assert_eq!(h.state().state.colony_forecast.horizon_days, 3);
        h.get_by_label("Stall timeline \u{00b7} 2 marks from now to +3 d");
        h.get_by_label("One visit covers");
        h.get_by_label("12 h").click();
        h.run_steps(3);
        assert_eq!(h.state().state.colony_forecast.visit_interval_hours, 12);
        // With the full horizon back and three days per visit, the
        // expiry five days out is still a later visit. The reminder
        // summary reads the same visits.
        h.get_by_label("14 d").click();
        h.run_steps(3);
        h.get_by_label("72 h").click();
        h.run_steps(3);
        h.get_by_label("Visit by 28 Nov 13:00 UTC \u{00b7} 2 due within 72 h \u{00b7} 1 later");
        let now = h.state().state.now_utc().timestamp();
        let summary = h
            .state()
            .state
            .colony_forecast
            .visit_summary(PILOT, PLANET, now)
            .expect("dated visits");
        assert_eq!(
            summary.visits.iter().map(|v| v.due).collect::<Vec<_>>(),
            vec![2, 1]
        );
        assert_clean(&h, size);
    }
}

#[test]
fn colony_forecast_ambiguous_route_labels() {
    for size in harness::VIEWPORTS {
        // A shared buffer with verified routes: times are a range.
        let h = panel(Scene::Contended, size);
        h.get_by_label("Shared buffer \u{00b7} times are ranges");
        h.get_by_label("28 Nov 14:00 UTC to 28 Nov 15:00 UTC");
        h.get_by_label(
            "Temperate Advanced Industry Facility \u{00d7} 2 \u{00b7} Ukomi Superconductor \u{00b7} fed from Temperate Launchpad",
        );
        h.get_by_label("2 to 3 cycles left");
        h.get_by_label("in 2h 0m to 3h 0m");
        // The colony's first stall is certain even though its victim is not.
        h.get_by_label("Visit by 28 Nov 14:00 UTC \u{00b7} 2 due within 24 h \u{00b7} 0 later");
        h.get_by_label("3 assumptions");
        assert_clean(&h, size);

        // An unrouted factory and a route without its link: the
        // status is explicit and each gap is named.
        let h = panel(Scene::Indeterminate, size);
        h.get_by_label("Routes indeterminate");
        // Its times are shown, but they date no visit.
        h.get_by_label("No visit time \u{00b7} routes indeterminate");
        h.get_by_label(
            "No route in \u{00b7} Temperate Advanced Industry Facility \u{00b7} Synthetic Oil",
        );
        h.get_by_label(
            "No route in \u{00b7} Temperate Advanced Industry Facility \u{00b7} Superconductors",
        );
        h.get_by_label(
            "No route out \u{00b7} Temperate Advanced Industry Facility \u{00b7} Ukomi Superconductors",
        );
        h.get_by_label(
            "Route without a reported link \u{00b7} Temperate Advanced Industry Facility \u{00b7} Synthetic Oil",
        );
        // The 900 units behind the unlinked route are never drawn:
        // the verified routes still give the same range.
        h.get_by_label("28 Nov 14:00 UTC to 28 Nov 15:00 UTC");
        h.get_by_label("4 assumptions");
        assert_clean(&h, size);
    }
}

#[test]
fn colony_forecast_stale_observation_is_labelled() {
    let size = harness::VIEWPORTS[0];
    let mut h = panel(Scene::Warning, size);
    assert!(h
        .query_by_label(mimir::ui::planets::forecast::STALE_OBSERVATION)
        .is_none());
    // The same colony, last read from ESI 73 hours ago.
    let now = h.state().state.now_utc().timestamp();
    h.state_mut().state.colony_forecast.observed(
        PlanetSelection {
            character_id: PILOT,
            planet_id: PLANET,
        },
        true,
        now - 73 * 3600,
    );
    h.run_steps(3);
    h.get_by_label(mimir::ui::planets::forecast::STALE_OBSERVATION);
    h.get_by_label("No visit time \u{00b7} observation older than 72 h");
    h.get_by_label("Colony state 28 Nov 12:00 UTC \u{00b7} read 25 Nov 11:00 UTC");
    assert_eq!(
        h.state()
            .state
            .colony_forecast
            .visit_summary(PILOT, PLANET, now),
        None
    );
}

#[test]
fn colony_forecast_incomplete_detail_is_labelled_not_verified() {
    let size = harness::VIEWPORTS[0];
    // The summary lists six pins and the detail returned none.
    let h = panel_with(
        PlanetColonyDetail::default(),
        "2026-11-28T12:00:00Z",
        6,
        size,
    );
    h.get_by_label("Colony detail incomplete");
    h.get_by_label("Colony detail incomplete \u{00b7} 0 of 6 pins returned");
    h.get_by_label("No visit time \u{00b7} colony detail incomplete");
    assert!(h.query_by_label("No stall inside 14 days").is_none());
    assert!(h.query_by_label("Routes verified").is_none());
    assert_clean(&h, size);

    // Three of six: what the partial detail shows is listed, but
    // it is not called verified and dates no visit.
    let h = panel_with(detail(Scene::Healthy), "2026-11-28T12:00:00Z", 6, size);
    h.get_by_label("Colony detail incomplete");
    h.get_by_label("Colony detail incomplete \u{00b7} 2 of 6 pins returned");
    h.get_by_label("No visit time \u{00b7} colony detail incomplete");
    assert!(h.query_by_label("No stall inside 14 days").is_none());
    let h = panel_with(detail(Scene::Warning), "2026-11-28T12:00:00Z", 9, size);
    h.get_by_label("Colony detail incomplete \u{00b7} 4 of 9 pins returned");
    h.get_by_label("No visit time \u{00b7} colony detail incomplete");
    h.get_by_label("Input starvation");
    assert!(h.query_by_label("Routes verified").is_none());
    let now = h.state().state.now_utc().timestamp();
    assert_eq!(
        h.state()
            .state
            .colony_forecast
            .visit_summary(PILOT, PLANET, now),
        None
    );
    assert_clean(&h, size);
}

#[test]
fn colony_forecast_future_snapshot_renders_without_a_visit() {
    for size in harness::VIEWPORTS {
        // The colony's update is stamped fifteen days after the
        // demo clock, past the fourteen-day horizon. The timeline
        // span must stay positive.
        let detail = detail(Scene::Warning);
        let pins = detail.pins.len() as i64;
        let mut h = panel_with(detail, "2026-12-13T12:00:00Z", pins, size);
        h.get_by_label("Colony forecast");
        h.get_by_label("Colony detail incomplete");
        h.get_by_label("Colony update time is in the future");
        h.get_by_label("No visit time \u{00b7} colony detail incomplete");
        // The shortest horizon and every interval still render.
        h.get_by_label("3 d").click();
        h.get_by_label("12 h").click();
        h.run_steps(3);
        h.get_by_label("Colony update time is in the future");
        assert_clean(&h, size);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn colony_forecast_state_snapshots() {
    if !harness::adapter_available_or_skip("Colony forecast snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, scene) in [
        ("healthy", Scene::Healthy),
        ("warning", Scene::Warning),
        ("ambiguous", Scene::Indeterminate),
    ] {
        for size in harness::VIEWPORTS {
            let mut h = panel(scene, size);
            h.get_by_label("Colony forecast");
            h.snapshot_options(
                format!("card_694/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
