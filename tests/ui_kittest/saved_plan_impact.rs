use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::sde::impact::{check_plans, Report};
#[path = "../fixtures/impact.rs"]
mod fixture;

fn view(incomplete: bool, size: (f32, f32)) -> Harness<'static, Report> {
    let mut snapshot = fixture::pair();
    if incomplete {
        snapshot["tables"]
            .as_object_mut()
            .unwrap()
            .remove("blueprints");
    }
    let mut files = fixture::files();
    files.pop();
    let (text, valid) = check_plans(Some(files), Some(snapshot.to_string()), true).unwrap();
    assert_ne!(valid, incomplete, "{text}");
    let report: Report = serde_json::from_str(&text).unwrap();
    assert_eq!(report.json(), text);
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            |ui, r| mimir::ui::dashboard::show_plan_impact(ui, r),
            report,
        )
}

#[test]
fn saved_plan_impact_dashboard_labels() {
    for incomplete in [false, true] {
        let mut h = view(incomplete, (1280., 800.));
        h.run_steps(2);
        for text in [
            "Saved plan review",
            "Scout",
            "Frame build",
            "Control",
            "Unchanged",
            "225 to 250 m/s",
            if incomplete {
                "Unverified"
            } else {
                "12 to 30 units"
            },
        ] {
            assert!(h.query_all_by_label(text).next().is_some(), "{text}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn saved_plan_impact_dashboard_snapshots() {
    if !harness::adapter_available_or_skip("Saved plan review") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, incomplete) in [("verified", false), ("unverified", true)] {
        for size in harness::VIEWPORTS {
            let mut h = view(incomplete, size);
            h.run_steps(2);
            h.snapshot_options(
                format!("card_703/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
