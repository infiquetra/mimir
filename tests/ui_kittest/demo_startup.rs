//! Explicit demo view routing through the real startup and shell render paths.

use egui_kittest::kittest::Queryable;
use mimir::app::state::View;

use crate::harness;

#[test]
fn demo_startup_renders_only_the_requested_view_in_the_dock() {
    let surfaces = [
        ("dashboard", View::Dashboard, "Skill queue & hull unlocks"),
        (
            "characters",
            View::Characters,
            "Switch character (PageUp/PageDown)",
        ),
        ("skills", View::Skills, "Skill catalogue (by SDE group)"),
        ("wallet", View::Wallet, "Period:"),
        ("market", View::Market, "Items you hold"),
        ("industry", View::Industry, "Production Flow (Sankey)"),
        ("pantry", View::Pantry, "Fit readiness"),
        ("fittings", View::Fittings, "Saved fittings"),
        ("combat-aar", View::CombatAar, "Encounter"),
        ("starmap", View::StarMap, "Find system"),
        ("intel", View::Intel, "Live intel feed"),
    ];

    for size in harness::VIEWPORTS {
        for (name, view, content) in surfaces {
            let from_cli = View::from_cli_name(name).expect("recognized review surface");
            assert_eq!(from_cli, view);
            let mut app = harness::demo_app();
            app.apply_initial_view(from_cli);
            let mut rendered = harness::shell_harness(app, size);
            rendered.run_steps(3);

            assert_eq!(rendered.state().state.view, view);
            let pane_label = format!("{} pane", view.label());
            let pane = rendered.get_by_role_and_label(egui::Role::Group, &pane_label);
            let content_rect = pane.get_by_label(content).rect();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(size.0, size.1));
            assert!(
                content_rect.is_positive() && screen.contains_rect(content_rect),
                "{name} startup content {content:?} is outside the {size:?} screen: {content_rect:?}"
            );
            for other in View::ALL.into_iter().filter(|other| *other != view) {
                let other_label = format!("{} pane", other.label());
                assert!(
                    rendered
                        .query_by_role_and_label(egui::Role::Group, &other_label)
                        .is_none(),
                    "{name} startup also rendered {other_label} at {size:?}"
                );
            }
            harness::assert_structural(&rendered, view, size);
        }
    }
}

#[test]
fn demo_without_a_startup_override_keeps_split_workspace_navigation() {
    let mut rendered = harness::shell_harness(harness::demo_app(), harness::VIEWPORTS[0]);
    rendered.get_by_role_and_label(egui::Role::Group, "Dashboard pane");
    harness::show_view(&mut rendered, View::Fittings);
    for label in ["Fittings pane", "Combat AAR pane"] {
        rendered.get_by_role_and_label(egui::Role::Group, label);
    }
}
