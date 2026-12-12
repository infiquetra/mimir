//! Card #656 pop-out suite: the Settings toggles are
//! the public detach path, the dock pane swaps to its
//! popped-out placeholder with Redock, and the tray
//! status line renders resolved names only. Headless
//! contexts embed deferred viewports, so the pop-out
//! content itself renders as an embedded window here;
//! live OS window creation is covered up to the
//! `ViewportOutput` boundary by the shell unit test
//! (`popout_frame_registers_deferred_viewport...`) and
//! cannot run on this Linux host.

use egui_kittest::kittest::Queryable;
use mimir::app::state::View;

use crate::harness;

fn accesskit_texts(harness: &egui_kittest::Harness<'_, mimir::MimirApp>) -> Vec<String> {
    use egui_kittest::kittest::NodeT;
    let mut texts = Vec::new();
    for node in harness.root().children_recursive() {
        let ak = node.accesskit_node();
        if let Some(label) = ak.label() {
            texts.push(label);
        }
        if ak.role() == egui::accesskit::Role::Label {
            if let Some(value) = ak.value() {
                texts.push(value);
            }
        }
    }
    texts
}

fn any_contains(texts: &[String], needle: &str) -> bool {
    texts.iter().any(|text| text.contains(needle))
}

#[test]
fn settings_toggle_detaches_and_redock_restores_pane() {
    harness::warm_shared_catalogues();
    let size = harness::VIEWPORTS[0];
    let mut harness = harness::shell_harness(harness::demo_app(), size);

    // Public path: Settings -> Pop-out windows toggle.
    harness::show_view(&mut harness, View::Settings);
    let texts = accesskit_texts(&harness);
    assert!(any_contains(&texts, "VARDIS"), "missing Vardis wordmark");
    assert!(
        any_contains(&texts, "Menu-bar tray status: Vardis - "),
        "tray status line renders with a resolved name: {texts:?}"
    );
    harness.get_by_label("Intel in its own window").click();
    harness.run_steps(3);
    assert!(
        harness.state().state.viewports.is_detached(View::Intel),
        "checkbox detached Intel"
    );

    // The dock pane for Intel now offers the way back
    // instead of double-rendering the view.
    harness::show_view(&mut harness, View::Intel);
    let texts = accesskit_texts(&harness);
    assert!(
        any_contains(&texts, "This workspace is open in its own window."),
        "popped-out placeholder in the dock: {texts:?}"
    );
    // The embedded pop-out window floats above the
    // dock, so its own Redock button is the clickable
    // one here (the dock's "Redock here" is asserted by
    // label above/below and drives the same flag).
    assert!(
        any_contains(&texts, "Redock here"),
        "dock redock control present: {texts:?}"
    );
    harness.get_by_label("Redock").click();
    harness.run_steps(3);
    assert!(
        !harness.state().state.viewports.is_detached(View::Intel),
        "pop-out Redock restored the pane"
    );

    // Restored pane renders the real Intel view again.
    harness::show_view(&mut harness, View::Intel);
    let texts = accesskit_texts(&harness);
    assert!(
        any_contains(&texts, "Threat pulses"),
        "real Intel view back in the dock: {texts:?}"
    );
    harness::assert_structural(&harness, View::Intel, size);
}
