//! The packaged first task uses the real dock with no backends or runtime.

use egui_kittest::{
    kittest::{NodeT, Queryable},
    Harness,
};
use mimir::app::state::{AuthState, LoadState, View};
use mimir::MimirApp;

use crate::harness;

fn empty_profile(size: (f32, f32)) -> Harness<'static, MimirApp> {
    // Exit demo in a backend-free shell. A live constructor would probe
    // the host keyring even without a database.
    let mut app = harness::demo_app();
    app.state.demo = false;
    let mut h = harness::shell_harness(app, size);
    h.run_steps(3);
    assert!(!h.state().state.demo);
    assert!(h.state().state.characters.is_empty());
    h
}

fn welcome_snapshot(h: &Harness<'_, MimirApp>, size: (f32, f32)) -> String {
    harness::assert_structural(h, View::Dashboard, size);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(size.0, size.1));
    let group = h.get_by_role_and_label(egui::Role::Group, "Offline demo");
    let mut snapshot = String::new();
    for node in group.children_recursive() {
        let widget = node.accesskit_node();
        if widget.role() == egui::accesskit::Role::TextRun {
            continue;
        }
        if let Some(text) = widget.label().or_else(|| widget.value()) {
            assert!(
                node.rect().is_positive() && screen.contains_rect(node.rect()),
                "{text}"
            );
            snapshot.push_str(&format!("{:?} {text}\n", widget.role()));
        }
    }
    snapshot
}

#[test]
fn packaged_demo_check_rifter_in_pantry() {
    harness::warm_dogma();
    for size in harness::VIEWPORTS {
        let mut h = empty_profile(size);
        assert_eq!(
            welcome_snapshot(&h, size),
            include_str!("../snapshots/card_699/welcome.txt")
        );
        h.get_by_label("Try offline demo").focus();
        h.step();
        assert!(h.get_by_label("Try offline demo").is_focused());
        h.key_press(egui::Key::Enter);
        h.run_steps(4);
        assert!(h.state().state.demo);
        assert!(!h.state().state.login_requested);
        assert_eq!(h.state().state.view, View::Fittings);
        harness::assert_structural(&h, View::Fittings, size);
        let pane = h.get_by_role_and_label(egui::Role::Group, "Fittings pane");
        pane.get_by_label("Choose saved fitting: Close-range Rifter")
            .click();
        h.run_steps(3);
        h.get_by_label("Mission Runner · Rifter").click();
        h.run_steps(3);
        let pane = h.get_by_role_and_label(egui::Role::Group, "Fittings pane");
        pane.get_by_label("Choose saved fitting: Mission Runner");
        pane.get_by_label("Rifter");
        pane.get_by_label("Fit actions").click();
        h.run_steps(3);
        h.get_by_label("Plan in Pantry").click();
        h.run_steps(3);
        assert_eq!(h.state().state.view, View::Pantry);
        assert_eq!(h.state().state.station.fit_name, "Mission Runner");
        let pantry = h.get_by_role_and_label(egui::Role::Group, "Pantry pane");
        pantry.get_by_label("Fit readiness");
        pantry.get_by_label("Choose station").click();
        h.run_steps(3);
        h.get_by_label("Jita IV - Moon 4 - Caldari Navy Assembly Plant")
            .click();
        h.run_steps(3);
        harness::assert_structural(&h, View::Pantry, size);
        let pantry = h.get_by_role_and_label(egui::Role::Group, "Pantry pane");
        pantry.get_by_label("0 of 1 ready here");
        pantry.get_by_label("Rifter");
        pantry.get_by_label("Need 1 · Local 1 · Free 1");
        pantry.get_by_label("10 missing");
        pantry.get_by_label("Isogen");
    }
}

#[test]
fn packaged_demo_retry_incomplete_bundle() {
    for size in harness::VIEWPORTS {
        let mut app = harness::demo_app();
        app.state.reset_for_mode_switch();
        app.state.fittings = LoadState::Error("Demo data failed to load".into());
        let mut h = harness::shell_harness(app, size);
        h.run_steps(3);
        assert_eq!(
            welcome_snapshot(&h, size),
            include_str!("../snapshots/card_699/incomplete.txt")
        );
        h.get_by_label("Retry offline demo").click();
        h.run_steps(4);
        assert!(h.state().state.demo);
        assert_eq!(h.state().state.view, View::Fittings);
        h.get_by_label("Choose saved fitting: Close-range Rifter");
    }
}

#[test]
fn packaged_demo_defers_to_active_sign_in() {
    let mut h = empty_profile(harness::VIEWPORTS[0]);
    h.state_mut().state.auth = AuthState::AwaitingCallback;
    h.step();
    let start = h.get_by_label("Try offline demo");
    assert!(start.accesskit_node().is_disabled());
    start.click();
    h.run_steps(3);
    assert!(!h.state().state.demo);
    assert!(h.state().state.auth.is_busy());
}
