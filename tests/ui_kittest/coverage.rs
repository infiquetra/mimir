use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::app::state::AppState;
use mimir::storage::{
    coverage::{Record, Source, Status},
    repositories::CharacterRow,
};

const LYRA: i64 = 900000001;
const ORION: i64 = 900000002;
const KANA: i64 = 900000003;

fn record(owner: i64, source: Source, status: Status, now: i64) -> Record {
    let complete = matches!(status, Status::Complete | Status::GenuineEmpty);
    Record {
        owner,
        source,
        status,
        requested_at: now - 120,
        completed_at: now - 60,
        observed_at: (complete || status == Status::Partial).then_some(now - 3600),
        expires_at: complete.then_some(now + 600),
        retry_at: (status == Status::WaitingToRetry).then_some(now + 300),
        etag: Some("synthetic-private-etag".to_string()),
        pages: if complete { 3 } else { 2 },
        expected: Some(3),
        count: if status == Status::GenuineEmpty { 0 } else { 8 },
    }
}

fn add_record(state: &mut AppState, owner: i64, source: Source, status: Status) {
    let now = state.now_utc().timestamp();
    state
        .coverage
        .records
        .insert((owner, source), record(owner, source, status, now));
}

/// AppState with no shell, runtime, database, or network. Demo time keeps the
/// snapshots fixed. The action test uses live mode for button enablement.
fn fixture(demo: bool, incomplete: bool) -> AppState {
    let mut state = AppState::new(demo);
    state.characters = [
        (LYRA, "Lyra Vale"),
        (ORION, "Orion Shore"),
        (KANA, "Kana Snow"),
    ]
    .into_iter()
    .map(|(character_id, name)| CharacterRow {
        character_id,
        name: name.into(),
        ..Default::default()
    })
    .collect();
    state.active_character_id = Some(LYRA);

    for (owner, failed_status) in [(ORION, Status::Partial), (KANA, Status::Revoked)] {
        let status = if incomplete {
            failed_status
        } else {
            Status::Complete
        };
        add_record(&mut state, owner, Source::Assets, status);
    }
    add_record(&mut state, LYRA, Source::Assets, Status::GenuineEmpty);
    add_record(&mut state, LYRA, Source::Skills, Status::Complete);
    let jobs = if incomplete {
        Status::WaitingToRetry
    } else {
        Status::Complete
    };
    add_record(&mut state, LYRA, Source::Jobs, jobs);
    state.market_selected_type_id = Some(34);
    state.market_selected_type_name = Some("Tritanium".into());
    let market = Source::Market {
        region: state.market_region_id,
        type_id: 34,
    };
    let market_status = if incomplete {
        Status::Offline
    } else {
        Status::Complete
    };
    add_record(&mut state, LYRA, market, market_status);
    state
}

fn panel(state: AppState, assets_only: bool, size: (f32, f32)) -> Harness<'static, AppState> {
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, state| mimir::ui::coverage::show(ui, state, assets_only),
            state,
        )
}

fn expand(h: &mut Harness<'_, AppState>) {
    h.get_by_label("Coverage details").click();
    h.run_steps(2);
}

#[test]
fn decision_coverage_pantry_labels_and_retained_observation() {
    for size in harness::VIEWPORTS {
        let mut state = fixture(true, true);
        // Even if an old record survives revocation, its observation stays hidden.
        let previous_observation = state.now_utc().timestamp() - 7200;
        state
            .coverage
            .records
            .get_mut(&(KANA, Source::Assets))
            .unwrap()
            .observed_at = Some(previous_observation);
        let mut h = panel(state, true, size);
        h.get_by_label("Asset coverage · 1 of 3 pilots included");
        assert!(h.query_by_label("Orion Shore").is_none());
        expand(&mut h);
        for label in [
            "Lyra Vale",
            "Orion Shore",
            "Kana Snow",
            "Assets · Confirmed empty",
            "Assets · Incomplete pages",
            "Assets · Access revoked",
            "Excluded since access was removed.",
            "Pages 2/3",
            "Last complete 2026-11-28 11:00 UTC · 1h 0m ago",
            "No complete observation",
        ] {
            // Several pilots can share the same last observation time.
            assert!(
                h.query_all_by_label(label).next().is_some(),
                "missing {label:?}"
            );
        }
        assert!(h
            .query_by_label("Last complete 2026-11-28 10:00 UTC · 2h 0m ago")
            .is_none());
        h.check_accessibility();
        harness::check_paint_bounds(&h.output().shapes, size).unwrap();
        for text in harness::painter_texts(&h.output().shapes) {
            assert!(
                !harness::contains_raw_eve_id(&text),
                "raw identifier {text:?}"
            );
            assert!(!text.contains("synthetic-private-etag"));
        }
        assert!(h.state().coverage.action.is_none());
    }
}

#[test]
fn decision_coverage_dashboard_active_pilot_and_market_selection() {
    let mut h = panel(fixture(true, true), false, harness::VIEWPORTS[0]);
    h.get_by_label("Data coverage · 2 of 4 sources current");
    expand(&mut h);
    for label in [
        "Lyra Vale",
        "Skills · Complete",
        "Assets · Confirmed empty",
        "Industry jobs · Waiting to retry",
        "Market book · Offline",
        "Tritanium · The Forge (Jita)",
        "Retry after 2026-11-28 12:05 UTC",
    ] {
        h.get_by_label(label);
    }
    assert!(h.query_by_label("Orion Shore").is_none());
    assert!(h.query_by_label("Kana Snow").is_none());
    assert!(h.state().coverage.action.is_none());

    h.state_mut().market_selected_type_id = None;
    h.run_steps(2);
    h.get_by_label("Data coverage · 2 of 3 sources current");
    h.get_by_label("Market book · no item selected");
    assert!(h.query_by_label("Market book · Offline").is_none());
}

#[test]
fn decision_coverage_recovery_targets_one_pilot_and_honors_retry_window() {
    let mut h = panel(fixture(false, true), true, harness::VIEWPORTS[0]);
    expand(&mut h);
    assert!(h.state().coverage.action.is_none());

    let now = h.state().now_utc().timestamp();
    let key = (ORION, Source::Assets);
    h.state_mut()
        .coverage
        .records
        .get_mut(&key)
        .unwrap()
        .retry_at = Some(now + 300);
    h.run_steps(2);
    h.get_by_label("Retry assets for Orion Shore").click();
    h.run_steps(2);
    assert!(h.state().coverage.action.is_none());

    h.state_mut()
        .coverage
        .records
        .get_mut(&key)
        .unwrap()
        .retry_at = Some(now - 1);
    h.run_steps(2);
    h.get_by_label("Retry assets for Orion Shore")
        .click_accesskit();
    h.run_steps(2);
    assert_eq!(h.state_mut().coverage.action.take(), Some(key));

    h.get_by_label("Request access to assets for Kana Snow")
        .click_accesskit();
    h.run_steps(2);
    assert_eq!(
        h.state_mut().coverage.action.take(),
        Some((KANA, Source::Assets))
    );

    h.state_mut()
        .characters
        .retain(|pilot| pilot.character_id != KANA);
    h.run_steps(2);
    h.get_by_label("Asset coverage · 1 of 2 pilots included");
    assert!(h.query_by_label("Kana Snow").is_none());
    assert!(h
        .query_by_label("Request access to assets for Kana Snow")
        .is_none());
}

#[test]
fn decision_coverage_demo_without_evidence_omits_panel() {
    let mut state = fixture(true, false);
    state.coverage.records.clear();
    let h = panel(state, true, harness::VIEWPORTS[0]);
    assert!(h.query_by_label("Coverage details").is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn decision_coverage_success_and_incomplete_snapshots() {
    if !harness::adapter_available_or_skip("Decision coverage snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, incomplete) in [("success", false), ("incomplete", true)] {
        for size in harness::VIEWPORTS {
            let mut h = panel(fixture(true, incomplete), true, size);
            expand(&mut h);
            let summary = if incomplete {
                "Asset coverage · 1 of 3 pilots included"
            } else {
                "Asset coverage · 3 of 3 pilots included"
            };
            h.get_by_label(summary);
            h.snapshot_options(
                format!("card_681/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
