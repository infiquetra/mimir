use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::app::scout::ScoutStatus;
use mimir::app::state::{AppState, View};
use mimir::exploration::router::RouteMode;
use mimir::starmap::UniverseGraph;
use mimir::MimirApp;

const ENABLE_LABEL: &str = "Use EVE-Scout public connections";

fn route(view: View, outage: bool, size: (f32, f32)) -> Harness<'static, MimirApp> {
    let mut app = harness::demo_app();
    let state = &mut app.state;
    let graph = state.gate_graph().unwrap();
    let now = state.now_utc().timestamp();
    state.scout.enabled = true;
    state.scout.status = if outage {
        ScoutStatus::Unavailable
    } else {
        ScoutStatus::Ready
    };
    state.exploration_route_origin = "Jita".into();
    state.exploration_route_destination = "Eskunen".into();
    state.exploration_route_mode = RouteMode::Shortest;
    state.show_gate_route = view == View::StarMap;
    let snapshot = state.exploration_snapshot.as_mut().unwrap();
    let template = snapshot.connections[0].clone();
    // These synthetic reports replace four bundled gate hops with two wormhole legs.
    snapshot.fetched_at = now - if outage { 360 } else { 10 };
    snapshot.connections = [
        ("Jita", Some(now + 14_400), "ABC-123", "DEF-456"),
        ("Outuni", None, "GHI-789", "JKL-012"),
    ]
    .into_iter()
    .map(|(system, expiry, hub, far)| {
        let mut report = template.clone();
        report.record_key = format!("test-{system}");
        report.hub_system_id = graph.resolve_system("Thera").unwrap();
        report.far_system_id = graph.resolve_system(system).unwrap();
        report.hub_signature = Some(hub.into());
        report.far_signature = Some(far.into());
        report.reported_at = now - if outage { 600 } else { 60 };
        report.expires_at = expiry;
        report
    })
    .collect();

    let mut h = harness::shell_harness(app, size);
    harness::show_view(&mut h, view);
    h.get_by_label("Find route").click();
    h.run_steps(4);
    if outage {
        h.get_by_label("Public reports (2)").click();
        h.run_steps(4);
    }
    h
}

#[test]
fn public_connection_feed_route_details_and_fallback_in_both_views() {
    for view in [View::Exploration, View::StarMap] {
        for size in harness::VIEWPORTS {
            let h = route(view, false, size);
            harness::assert_structural(&h, view, size);
            for label in [
                ENABLE_LABEL,
                "Offline EVE-Scout example",
                "3 jumps with EVE-Scout · 5 by gates · 2 jumps saved",
                "Thera / Jita",
                "Thera / Outuni",
                "ABC-123 / DEF-456",
                "GHI-789 / JKL-012",
                "EVE-Scout · Reported 1 min ago",
                "Expires 2026-11-28 16:00 UTC",
                "Expiry not reported",
                "Confirm in game before travel",
            ] {
                assert!(
                    h.query_all_by_label(label).next().is_some(),
                    "{view:?} at {size:?} missing {label}"
                );
            }
            assert_eq!(
                h.query_all_by_label("Confirm in game before travel")
                    .count(),
                2
            );
            let route_result = h.state().state.exploration_route_result.as_ref().unwrap();
            assert_eq!(
                (route_result.jumps(), route_result.gate_jumps),
                (3, Some(5))
            );
            let graph = h.state().state.gate_graph().unwrap();
            assert_eq!(
                route_result.ordered_names(&graph).unwrap(),
                ["Jita", "Thera", "Outuni", "Eskunen"]
            );

            let h = route(view, true, size);
            harness::assert_structural(&h, view, size);
            for label in [
                "EVE-Scout unavailable",
                "Last complete update 2026-11-28 11:54 UTC",
                "EVE-Scout · Reported 10 min ago",
                "Stale report · Excluded by default",
                "5 jumps",
            ] {
                assert!(
                    h.query_all_by_label(label).next().is_some(),
                    "{view:?} at {size:?} missing {label}"
                );
            }
            let route_result = h.state().state.exploration_route_result.as_ref().unwrap();
            assert_eq!(route_result.jumps(), 5);
            assert!(route_result.public_keys.is_empty());
        }
    }
}

#[test]
fn public_connection_feed_live_opt_in_at_inspector_width() {
    let graph = UniverseGraph::shared_bundled().unwrap();
    for size in harness::VIEWPORTS {
        let graph = graph.clone();
        let mut h = Harness::builder()
            .with_context_setup(mimir::ui::theme::apply)
            .with_size(egui::vec2(size.0, size.1))
            .with_step_dt(harness::STEP_DT)
            .build_ui_state(
                move |ui, state: &mut AppState| {
                    let panel = ui.allocate_ui(egui::vec2(350.0, 0.0), |ui| {
                        mimir::ui::scout::show(ui, state, &graph);
                    });
                    assert!(panel.response.rect.width() <= 350.0 + harness::BOUNDS_TOLERANCE);
                },
                AppState::new(false),
            );
        assert!(!h.state().scout.enabled);
        h.get_by_label(ENABLE_LABEL).click();
        h.run_steps(2);
        assert!(h.state().scout.enabled);
        h.get_by_label("Waiting to update EVE-Scout");

        for (status, label) in [
            (ScoutStatus::Refreshing, "Updating EVE-Scout"),
            (ScoutStatus::Ready, "No public connections reported"),
            (ScoutStatus::Throttled, "EVE-Scout delayed"),
            (
                ScoutStatus::Permission,
                "EVE-Scout source permission unverified",
            ),
            (ScoutStatus::Unsupported, "EVE-Scout response unsupported"),
        ] {
            h.state_mut().scout.status = status;
            h.run_steps(2);
            h.get_by_label(label);
            h.check_accessibility();
            harness::check_paint_bounds(&h.output().shapes, size).unwrap();
        }

        h.get_by_label(ENABLE_LABEL).click();
        h.run_steps(2);
        assert!(!h.state().scout.enabled);
        assert!(h.query_by_label("EVE-Scout response unsupported").is_none());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn public_connection_feed_success_and_outage_snapshots() {
    if !harness::adapter_available_or_skip("EVE-Scout public connection snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (case, outage) in [("success", false), ("outage", true)] {
        for size in harness::VIEWPORTS {
            let mut h = route(View::Exploration, outage, size);
            h.snapshot_options(
                format!("card_686/{case}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
