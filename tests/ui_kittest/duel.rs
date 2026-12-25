use crate::{combat_aar, harness};
use egui_kittest::{kittest::Queryable, Harness};
use mimir::{
    app::state::View,
    fitting::{dogfight::search::Budget, parse_eft, shared_bundled_dogma, EftImportOutcome},
    names::{sde::Sde, FittingTypes, NameResolver},
    ui::{fittings, portraits::PortraitImageCache, theme},
    MimirApp,
};

fn draft(size: (f32, f32)) -> Harness<'static, MimirApp> {
    let types = FittingTypes::shared_bundled().unwrap();
    let rules = shared_bundled_dogma().unwrap();
    let sde = Sde::load_bundled().unwrap();
    let mut app = harness::demo_app();
    let EftImportOutcome::Imported(d) = parse_eft(
        "[Rifter, Projection]\n200mm AutoCannon II, EMP S\n200mm AutoCannon II, EMP S\n200mm AutoCannon II, EMP S\nMedium Ancillary Shield Booster, Navy Cap Booster 50",
        &types,
    ) else { panic!("fixture must import") };
    assert!(d.report.issues.is_empty());
    app.state.fittings_import_owner = app.state.active_character_id;
    app.state.fittings_imported = Some(d);
    let mut cache = PortraitImageCache::default();
    let resolver = NameResolver::default();
    let mut h = Harness::builder()
        .with_context_setup(theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, app: &mut MimirApp| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    fittings::show(
                        ui,
                        &mut app.state,
                        &resolver,
                        Some(&types),
                        &sde,
                        &mut cache,
                        Some(&rules),
                        false,
                        None,
                    );
                });
            },
            app,
        );
    h.run_steps(3);
    h.get_by_label("Duel draft").click_accesskit();
    h.step();
    // The preset opponent, as outside the demo. It starts no practice fights.
    let duel = h.state_mut().state.duel.as_mut().unwrap();
    duel.threats = mimir::app::duel::Duel::default().threats;
    duel.cache = None;
    h.run_steps(36);
    h
}

fn replay(size: (f32, f32)) -> Harness<'static, MimirApp> {
    let mut h = combat_aar::full_pane_harness(size);
    h.run_steps(3);
    h.get_by_label("What-If Replay").click_accesskit();
    h.run_steps(36);
    h
}

#[test]
fn duel_crossover_interactive_profiles_and_replay_are_local() {
    for size in harness::VIEWPORTS {
        for (view, mut h) in [
            (View::Fittings, draft(size)),
            (View::CombatAar, replay(size)),
        ] {
            harness::assert_structural(&h, view, size);
            for label in ["Projection only", "All V", "Pilot integrity", "Capacitor and opposition", "Range crossover",
                "Opponent skills, implants and charges unverified · Jamming, tracking disruption, damping and target painting unmodeled"] {
                h.get_by_label(label);
            }
            if view == View::CombatAar {
                h.get_by_label("Hypothetical opponents · Start at full strength");
                let r = h.state().state.duel_replay.as_ref().unwrap();
                assert!(r.cache.is_some());
            } else {
                let duel = h.state().state.duel.as_ref().unwrap();
                let c = duel.cache.as_ref().unwrap();
                assert_eq!(c.bands.len(), 31);
                assert_eq!(c.pilot.weapons.len(), 3);
                assert_eq!(c.pilot.repairs[0].charges, 9);
                h.get_by_label("Active Pilot").click_accesskit();
                h.run_steps(2);
                assert!(h.state().state.duel.as_ref().unwrap().use_active);
            }
            h.get_by_label("Add brawler").click_accesskit();
            h.run_steps(3);
            h.get_by_label("2 opposing hulls");
            assert!(h.state().state.fittings_write_requested.is_none());
            assert!(h.state().state.demo);
            h.state_mut().state.cycle_character(1);
            assert!(h.state().state.duel.is_none());
            assert!(h.state().state.duel_replay.is_none());
        }
    }
}

#[test]
fn duel_crossover_pasted_stack_and_controls_invalidate_only_affected_series() {
    let mut h = draft((1280., 800.));
    h.get_by_label("Choose fits or paste an opponent")
        .click_accesskit();
    h.run_steps(4);
    h.state_mut().state.duel.as_mut().unwrap().paste =
        "[Rifter, Projection]\n200mm AutoCannon II, EMP S".into();
    h.get_by_label("Replace with pasted fit").click_accesskit();
    h.run_steps(3);
    let duel = h.state().state.duel.as_ref().unwrap();
    assert!(duel.paste.is_empty());
    assert_eq!(duel.threats[0].name, "Rifter");
    assert!(duel.cache.as_ref().unwrap().bands.len() < 4);
    h.state_mut().state.duel.as_mut().unwrap().paste = "[Unresolved hull, Draft]".into();
    h.get_by_label("Add pasted opponent").click_accesskit();
    h.run_steps(3);
    h.get_by_label("Could not resolve this fitting · Opponents unchanged");
    assert_eq!(h.state().state.duel.as_ref().unwrap().threats.len(), 1);
    h.get_by_label("Pressure, charges and repair cycles")
        .click_accesskit();
    h.run_steps(4);
    h.check_accessibility();
    for _ in 0..5 {
        h.get_by_label("Add brawler").click_accesskit();
        h.run_steps(3);
    }
    assert_eq!(h.state().state.duel.as_ref().unwrap().threats.len(), 5);
    assert!(h.state().state.fittings_write_requested.is_none());
}

#[test]
fn duel_flying_advice_appears_for_a_real_opponent() {
    let mut h = draft((1280., 800.));
    let duel = h.state_mut().state.duel.as_mut().unwrap();
    duel.coach.budget = Budget::quick();
    h.get_by_label("Choose fits or paste an opponent")
        .click_accesskit();
    h.run_steps(4);
    h.state_mut().state.duel.as_mut().unwrap().paste =
        "[Rifter, Projection]\n200mm AutoCannon II, EMP S\n1MN Afterburner II\nWarp Scrambler II"
            .into();
    h.get_by_label("Replace with pasted fit").click_accesskit();
    h.run_steps(3);
    for _ in 0..600 {
        if h.query_by_label("How this was worked out").is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        h.run_steps(1);
    }
    for label in [
        "Not tested for these fits",
        "Best start",
        "Range",
        "When to leave",
        "If both hold this range and speed",
    ] {
        h.get_by_label(label);
    }
    let chance = |h: &Harness<MimirApp>| {
        h.query_all_by_label_contains("If one ship is lost, it is")
            .count()
    };
    assert_eq!(chance(&h), 1, "the chance is shown once");
    h.get_by_label("How this was worked out").click_accesskit();
    h.run_steps(4);
    h.check_accessibility();
    // A second opponent has no advice.
    h.get_by_label("Add brawler").click_accesskit();
    h.run_steps(3);
    assert_eq!(chance(&h), 0);
    assert!(h
        .query_by_label("If both hold this range and speed")
        .is_none());
}

#[test]
fn duel_crossover_saved_and_variant_return_to_original_without_writes() {
    harness::warm_shared_catalogues();
    let mut h = harness::shell_harness(harness::demo_app(), (1280., 800.));
    harness::show_view(&mut h, View::Fittings);
    // An unarmed sample ship, so that no practice fights run here.
    h.state_mut().state.fittings_selected_fitting_id = Some(1);
    h.run_steps(3);
    for action in ["Tactical duel", "Duel variant"] {
        if action == "Duel variant" {
            h.get_by_label("Fork fit").click_accesskit();
            h.run_steps(3);
        }
        h.get_by_label(action).click_accesskit();
        h.run_steps(3);
        h.get_by_label("Range crossover");
        h.get_by_label("Back to fittings").click_accesskit();
        h.run_steps(3);
        h.get_by_label(action);
        assert!(h.state().state.fittings_write_requested.is_none());
    }
}

/// What a visitor to the offline demo gets from one click, for each pilot.
#[test]
fn demo_duel_gives_flying_advice_at_once() {
    harness::warm_shared_catalogues();
    let mut h = harness::shell_harness(harness::demo_app(), (1280., 800.));
    for (ship, call, odds) in [
        ("Rifter", "Take this fight", "theirs about 75%"),
        ("Punisher", "Leave this one", "yours about 65%"),
    ] {
        harness::show_view(&mut h, View::Fittings);
        h.get_by_label(&format!("Choose saved fitting: Close-range {ship}"));
        h.get_by_label("Tactical duel").click_accesskit();
        h.run_steps(3);
        let duel = h.state().state.duel.as_ref().unwrap();
        assert_eq!(duel.threats.len(), 1);
        assert_eq!(duel.threats[0].name, "Merlin");
        // The full practice, because the call is part of what the demo shows.
        for _ in 0..1200 {
            if h.query_by_label("How this was worked out").is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            h.run_steps(1);
        }
        h.get_by_label(call);
        h.get_by_label("Estimate");
        h.get_by_label(&format!("If one ship is lost, it is {odds} of the time"));
        harness::assert_structural(&h, View::Fittings, (1280., 800.));
        h.get_by_label("Back to fittings").click_accesskit();
        h.run_steps(3);
        h.state_mut().state.cycle_character(1);
        h.run_steps(5);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn duel_crossover_snapshots() {
    if !harness::adapter_available_or_skip("Duel and What-If Replay") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        for (name, mut h) in [("draft", draft(size)), ("replay", replay(size))] {
            h.snapshot_options(
                format!("card_711/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
