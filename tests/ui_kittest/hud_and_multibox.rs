//! Headless tactical HUD presentation and accessibility checks.

use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use mimir::app::state::AppState;
use mimir::daemon::clipboard_triage::DirectionalScan;
use mimir::daemon::shopping::ShoppingItem;
use mimir::daemon::ClipboardKind;
use mimir::hud::model::{HudPresentation, HudPreset};
use mimir::multibox::dock_strip::MultiboxLayoutMode;
use mimir::multibox::TccStatus;
use mimir::names::sde::Sde;
use mimir::ui::{hud_pill, settings, tokens::TOKENS};

fn assert_pill_labels(presentation: HudPresentation, size: (f32, f32)) {
    let title = presentation.title.clone();
    let detail = presentation.detail.clone();
    let harness = Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(crate::harness::STEP_DT)
        .build_ui_state(
            move |ui, bounds| *bounds = hud_pill::show(ui, &presentation).rect,
            egui::Rect::ZERO,
        );

    let title = harness.get_by_label(title.as_str()).rect();
    let detail = harness.get_by_label(detail.as_str()).rect();
    let pill = *harness.state();
    assert_eq!(pill.size(), egui::vec2(TOKENS.hud_width, TOKENS.hud_height));
    assert!(title.is_positive());
    assert!(detail.is_positive());
    assert!(title.bottom() <= detail.top());
    assert!(pill.contains_rect(title));
    assert!(pill.contains_rect(detail));
}

#[test]
fn hud_pill_renders_directional_scan_and_loot_cards() {
    let sde = Sde::load_bundled().expect("bundled skill catalogue");
    let mut state = AppState::new(true);
    let now = state.now_utc();
    let dscan = ClipboardKind::DirectionalScan(DirectionalScan {
        on_grid: 3,
        off_grid: 2,
        other_contacts: 4,
        estimated_mass_kg: None,
        hulls: Vec::new(),
    });
    let loot = ClipboardKind::Inventory(vec![ShoppingItem {
        type_id: 34,
        name: "Tritanium".into(),
        quantity: 500_000,
    }]);
    state.hud.toggle_layout_mode();
    for (kind, title) in [(dscan, "Directional scan"), (loot, "Loot")] {
        state.show_hud_clipboard_toast(&kind, now);
        let presentation = state.hud_presentation(now, &sde, None);
        assert_eq!(presentation.title, title);
        assert!(presentation.clipboard_toast);
        assert!(presentation.layout_mode);
        assert!(!presentation.detail.contains("500000"));
        for size in crate::harness::VIEWPORTS {
            assert_pill_labels(presentation.clone(), size);
        }
    }
}

#[test]
fn hud_pill_renders_three_presets_at_both_viewports() {
    let sde = Sde::load_bundled().expect("bundled skill catalogue");
    let mut state = AppState::new(true);
    let now = state.now_utc();
    for size in crate::harness::VIEWPORTS {
        for preset in [
            HudPreset::IntelProximity,
            HudPreset::SessionTimers,
            HudPreset::ClipboardToast,
        ] {
            state.hud.preset = preset;
            assert_pill_labels(state.hud_presentation(now, &sde, None), size);
        }
    }
}

fn flight_deck(state: AppState, size: (f32, f32)) -> Harness<'static, AppState> {
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(crate::harness::STEP_DT)
        .build_ui_state(settings::show_multibox, state)
}

#[test]
fn multibox_eula_demo_controls_and_tiles_are_accessible_and_unclipped() {
    for size in crate::harness::VIEWPORTS {
        let mut harness = flight_deck(AppState::new(true), size);
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(size.0, size.1));
        for label in [
            "Flight deck",
            "Enable multibox client previews",
            "15 fps",
            "240 px",
            "Click a tile to focus its client",
            "Cycle clients with Control–Option–Left or Right",
            "Dim previews when EVE is inactive",
            "Open Screen Recording settings",
            "Open Accessibility settings",
            "Omega multiboxing",
            "Simultaneous EVE Online clients require Omega on every account.",
            "Magnetic Dock Strip",
            "Enable Aster Vale preview",
            "Detach Aster Vale",
            "Aster Vale",
            "Calder Nyx",
            "Mara Orin",
            "Sable Rook",
        ] {
            let rect = harness.get_by_label(label).rect();
            assert!(rect.is_positive(), "{label} has empty bounds");
            assert!(viewport.contains_rect(rect), "{label} clipped: {rect:?}");
            assert!(!crate::harness::contains_raw_eve_id(label));
        }
        harness
            .get_by_label("Enable multibox client previews")
            .click();
        harness.get_by_label("Detach Aster Vale").click();
        harness.get_by_label("320 px").click();
        harness.run_steps(2);
        assert!(harness.state().multibox.visible);
        assert_eq!(harness.state().multibox.width, 320);
        assert_eq!(
            harness.state().multibox.pilot_settings("Aster Vale").layout,
            MultiboxLayoutMode::FreeFloatingTiles,
        );
        let rect = harness.get_by_label("Sable Rook").rect();
        assert!(
            viewport.contains_rect(rect),
            "wrapped preview clipped: {rect:?}"
        );
        harness.get_by_label("Snap Aster Vale to strip").click();
        harness.run_steps(1);
        assert_eq!(
            harness.state().multibox.pilot_settings("Aster Vale").layout,
            MultiboxLayoutMode::MagneticDockStrip,
        );
        assert!(harness.state().multibox.encode_settings(true).is_none());
    }
}

#[test]
fn multibox_eula_permission_status_and_settings_links_remain_visible() {
    for (status, label) in [
        (
            TccStatus::ScreenRecordingDenied,
            "Screen Recording required · pilot cards only",
        ),
        (
            TccStatus::AccessibilityDenied,
            "Accessibility required · pilot cards only",
        ),
    ] {
        let mut state = AppState::new(false);
        state.multibox.status = status;
        state.multibox.visible = true;
        let harness = flight_deck(state, (1280.0, 800.0));
        harness.get_by_label(label);
        harness.get_by_label("Open Screen Recording settings");
        harness.get_by_label("Open Accessibility settings");
    }
}
