//! Headless tactical HUD presentation and accessibility checks.

use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use mimir::app::state::AppState;
use mimir::daemon::clipboard_triage::DirectionalScan;
use mimir::daemon::shopping::ShoppingItem;
use mimir::daemon::ClipboardKind;
use mimir::hud::model::{HudPresentation, HudPreset};
use mimir::names::sde::Sde;
use mimir::ui::{hud_pill, tokens::TOKENS};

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
