//! Tier 1 coverage for the EVE client profile cloner card (#707). Every state
//! runs on the virtual demo tree, so no test reads a real EVE folder.
use crate::harness;
use egui_kittest::{
    kittest::{NodeT, Queryable},
    Harness,
};
use mimir::app::state::AppState;
use mimir::storage::repositories::CharacterRow;

fn panel(size: (f32, f32)) -> Harness<'static, AppState> {
    let mut state = AppState::new(true);
    state.characters = [(90_000_001, "Aria Voss"), (90_000_002, "Marcus Hale")]
        .map(|(character_id, name)| CharacterRow {
            character_id,
            name: name.to_string(),
            ..Default::default()
        })
        .to_vec();
    let mut h = Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            |ui, state: &mut AppState| {
                // The shell does this each frame in demo mode.
                let now = state.now_utc();
                state.profile_cloner.drain_demo(now);
                mimir::ui::settings::show_profile_cloner(ui, state);
            },
            state,
        );
    h.run_steps(3);
    h
}

fn click(h: &mut Harness<'static, AppState>, label: &str) {
    h.get_by_label(label).click();
    h.run_steps(3);
}

fn choose_marcus_and_skip_one(h: &mut Harness<'static, AppState>) {
    h.get_by_role_and_label(egui::Role::ComboBox, "Master character")
        .click();
    h.run_steps(3);
    click(h, "Marcus Hale");
    click(h, "Marcus Hale to Unlinked character 2");
}

/// No label or painted text may carry the numeric IDs from the file names.
fn assert_clean(h: &Harness<'static, AppState>, size: (f32, f32)) {
    harness::check_paint_bounds(&h.output().shapes, size).unwrap();
    let mut texts = harness::painter_texts(&h.output().shapes);
    for node in h.root().children_recursive() {
        let node = node.accesskit_node();
        texts.extend([node.label(), node.value()].into_iter().flatten());
    }
    assert!(!texts.is_empty());
    for text in texts {
        assert!(!harness::contains_raw_eve_id(&text), "{text}");
        assert!(!text.contains("90000") && !text.contains("70000"), "{text}");
        assert!(
            !text.contains("vardis-demo") && !text.contains(".dat"),
            "{text}"
        );
    }
}

#[test]
fn profile_cloner_discovery_names_profiles_pilots_and_fallbacks() {
    for size in harness::VIEWPORTS {
        let h = panel(size);
        for label in [
            "EVE client profiles",
            "EVE closed",
            "Check again",
            "Simulate a running EVE client",
            "Default · 4 characters · 2 accounts",
            "Fleet · 2 characters · 1 account",
            "Synced · blocked",
        ] {
            h.get_by_label(label);
        }
        h.get_by_role_and_label(egui::Role::ComboBox, "Master character");
        h.get_by_role_and_label(egui::Role::ComboBox, "Master account");
        assert!(h
            .get_by_label("Synced · blocked")
            .accesskit_node()
            .is_disabled());
        assert!(h.query_by_label("Find EVE profiles").is_none());
        assert!(h.query_by_label("Roll back last change").is_none());
        let state = h.state();
        assert_eq!(state.profile_cloner.profile().unwrap().name, "Default");
        assert_clean(&h, size);
        h.check_accessibility();
    }
}

#[test]
fn profile_cloner_preview_lists_each_source_to_target_replacement() {
    for size in harness::VIEWPORTS {
        let mut h = panel(size);
        for label in [
            "Aria Voss to Marcus Hale",
            "Aria Voss to Unlinked character 1",
            "Aria Voss to Unlinked character 2",
            "Account 1 to Account 2",
            "Differs · 172 KB becomes 180 KB",
            "Differs · 148 KB becomes 180 KB",
            "Differs · 146 KB becomes 180 KB",
            "Differs · 57 KB becomes 60 KB",
            "Saved 2026-11-26 09:00 UTC",
            "Clone to 4 files",
        ] {
            h.get_by_label(label);
        }
        assert!(h.state().profile_cloner.bundles.is_empty());

        choose_marcus_and_skip_one(&mut h);
        for label in [
            "Marcus Hale to Aria Voss",
            "Marcus Hale to Unlinked character 1",
            "Marcus Hale to Unlinked character 2",
            "Differs · 180 KB becomes 172 KB",
            "Skipped",
            "Clone to 3 files",
        ] {
            h.get_by_label(label);
        }
        assert!(h.query_by_label("Aria Voss to Marcus Hale").is_none());
        // Previewing wrote nothing and took no backup.
        assert!(h.state().profile_cloner.bundles.is_empty());
        assert!(h.state().profile_cloner.notice.is_none());

        click(&mut h, "Fleet · 2 characters · 1 account");
        h.get_by_label("Marcus Hale to Aria Voss");
        h.get_by_label("Clone to 1 file");
        assert_clean(&h, size);
    }
}

#[test]
fn profile_cloner_blocks_cloning_while_an_eve_client_runs() {
    for size in harness::VIEWPORTS {
        let mut h = panel(size);
        click(&mut h, "Simulate a running EVE client");
        for label in [
            "EVE running",
            "Quit EVE before cloning",
            "1 client running. EVE rewrites these files when it closes.",
            "Aria Voss to Marcus Hale",
        ] {
            h.get_by_label(label);
        }
        let clone = h.get_by_label("Clone to 4 files");
        assert!(clone.accesskit_node().is_disabled());
        clone.click();
        h.run_steps(3);
        let cloner = &h.state().profile_cloner;
        assert!(cloner.bundles.is_empty() && cloner.notice.is_none());
        assert!(cloner.preview.iter().all(|row| !row.identical));
        assert_clean(&h, size);

        // Closing the client lifts the block on the next check.
        click(&mut h, "Simulate a running EVE client");
        h.get_by_label("EVE closed");
        assert!(h.query_by_label("Quit EVE before cloning").is_none());
        assert!(!h
            .get_by_label("Clone to 4 files")
            .accesskit_node()
            .is_disabled());
    }
}

#[test]
fn profile_cloner_clone_then_one_click_rollback() {
    for size in harness::VIEWPORTS {
        let mut h = panel(size);
        click(&mut h, "Clone to 4 files");
        for label in [
            "Cloned 4 files after saving a backup",
            "Nothing to clone",
            "Backup 2026-11-28 12:00 UTC · before clone · 4 files",
            "Roll back last change",
        ] {
            h.get_by_label(label);
        }
        assert_eq!(h.get_all_by_label("Identical").count(), 4);
        assert!(h
            .get_by_label("Nothing to clone")
            .accesskit_node()
            .is_disabled());
        assert_clean(&h, size);

        // A running client blocks the rollback as well.
        click(&mut h, "Simulate a running EVE client");
        assert!(h
            .get_by_label("Roll back last change")
            .accesskit_node()
            .is_disabled());
        click(&mut h, "Simulate a running EVE client");

        click(&mut h, "Roll back last change");
        for label in [
            "Restored 4 files from the backup",
            "Clone to 4 files",
            "Aria Voss to Marcus Hale",
            "Differs · 172 KB becomes 180 KB",
            "Backup 2026-11-28 12:00 UTC · before restore · 4 files",
            "Backup 2026-11-28 12:00 UTC · before clone · 4 files",
        ] {
            h.get_by_label(label);
        }
        assert!(h.query_by_label("Identical").is_none());
        assert_eq!(h.state().profile_cloner.bundles.len(), 2);
        assert_clean(&h, size);
        h.check_accessibility();
    }
}

/// The virtual tree the demo card works on.
fn demo_tree(h: &Harness<'static, AppState>) -> std::sync::Arc<mimir::profile_cloner::MemoryFs> {
    h.state().profile_cloner.demo.as_ref().unwrap().fs.clone()
}

#[test]
fn profile_cloner_clone_submits_only_the_rows_shown_as_different() {
    let mut h = panel((1280.0, 800.0));
    let fs = demo_tree(&h);
    let dir = h.state().profile_cloner.profile().unwrap().dir.clone();
    let master = fs.file(&dir.join("core_char_90000001.dat")).unwrap();
    let matching = dir.join("core_char_90000003.dat");

    // One target already matches the master character.
    fs.add_file(&matching, &master, 1);
    click(&mut h, "Check again");
    h.get_by_label("Clone to 3 files");
    assert_eq!(h.get_all_by_label("Identical").count(), 1);
    assert_eq!(h.state().profile_cloner.plan().len(), 3);

    // Another program rewrites that file after the preview was drawn. The
    // button still says three files, and three is all the clone writes.
    fs.add_file(&matching, b"saved by another program", 2);
    click(&mut h, "Clone to 3 files");
    h.get_by_label("Cloned 3 files after saving a backup");
    h.get_by_label("Backup 2026-11-28 12:00 UTC · before clone · 3 files");
    assert_eq!(fs.file(&matching).unwrap(), b"saved by another program");

    // The next preview shows the rewritten file as a difference of its own.
    h.get_by_label("Clone to 1 file");
    assert_eq!(h.get_all_by_label("Identical").count(), 3);
    assert_clean(&h, (1280.0, 800.0));
    h.check_accessibility();
}

#[test]
fn profile_cloner_never_displays_an_identifier_shaped_folder_name() {
    let mut h = panel((1280.0, 800.0));
    let fs = demo_tree(&h);
    let chosen = h.state().profile_cloner.profile().unwrap().dir.clone();
    let install = chosen.parent().unwrap();
    // Folders a pilot named after a character or an account.
    for folder in ["settings_90000001", "settings_Alt_7000001_backup"] {
        fs.add_file(
            &install.join(folder).join("core_char_90000001.dat"),
            b"x",
            1,
        );
    }
    click(&mut h, "Check again");
    let names: Vec<_> = h
        .state()
        .profile_cloner
        .profiles
        .iter()
        .map(|profile| profile.name.clone())
        .collect();
    assert!(names.contains(&"90000001".to_string()), "{names:?}");
    assert!(names.contains(&"Alt_7000001_backup".to_string()));

    // Each gets a numbered label, and ordinary names are shown as they are.
    for label in [
        "Custom profile 1 · 1 character · 0 accounts",
        "Custom profile 2 · 1 character · 0 accounts",
        "Default · 4 characters · 2 accounts",
        "Fleet · 2 characters · 1 account",
        "Synced · blocked",
    ] {
        h.get_by_label(label);
    }
    // No label or painted text carries the digits from either folder name.
    assert_clean(&h, (1280.0, 800.0));

    // A masked profile can still be chosen and previewed.
    click(&mut h, "Custom profile 1 · 1 character · 0 accounts");
    let cloner = &h.state().profile_cloner;
    assert_eq!(cloner.profile().unwrap().name, "90000001");
    h.get_by_label("Nothing to clone");
    assert_clean(&h, (1280.0, 800.0));
    h.check_accessibility();
}

#[test]
fn settings_demo_switch_waits_for_live_profile_work_to_finish() {
    let mut state = AppState::new(false);
    // A live worker is still running: the shell holds its ticket here.
    state.profile_cloner.pending = Some(std::sync::Arc::new(()));
    let mut h = Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(1280.0, 800.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            |ui, state: &mut AppState| {
                egui::ScrollArea::vertical().show(ui, |ui| mimir::ui::settings::show(ui, state));
            },
            state,
        );
    h.run_steps(3);
    let switch = h.get_by_label("Demo mode (offline sample data)");
    assert!(switch.accesskit_node().is_disabled());
    switch.click();
    h.run_steps(3);
    assert!(!h.state().demo && h.state().profile_cloner.working());

    // The worker reports, and the switch is available again.
    h.state_mut().profile_cloner.pending = None;
    h.run_steps(3);
    assert!(!h
        .get_by_label("Demo mode (offline sample data)")
        .accesskit_node()
        .is_disabled());
}

#[test]
fn profile_cloner_live_mode_reads_nothing_until_asked() {
    // No shell runs here, so a queued action proves the view only asked.
    let mut h = Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(1280.0, 800.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            mimir::ui::settings::show_profile_cloner,
            AppState::new(false),
        );
    h.run_steps(3);
    h.get_by_label("EVE client profiles");
    assert!(h.query_by_label("Simulate a running EVE client").is_none());
    assert!(h.query_by_label("Check again").is_none());
    let cloner = &h.state().profile_cloner;
    assert!(!cloner.scanned && cloner.action.is_none() && cloner.demo.is_none());

    h.get_by_label("Find EVE profiles").click();
    h.run_steps(3);
    let cloner = &h.state().profile_cloner;
    assert_eq!(
        cloner.action,
        Some(mimir::app::profile_cloner::Action::Scan)
    );
    assert!(!cloner.scanned && cloner.pending.is_none());
    assert!(h
        .get_by_label("Find EVE profiles")
        .accesskit_node()
        .is_disabled());
    h.check_accessibility();
}

#[cfg(target_os = "linux")]
#[test]
fn profile_cloner_snapshots() {
    if !harness::adapter_available_or_skip("profile cloner snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for name in ["discovery", "diff_preview", "running_client", "rollback"] {
        for size in harness::VIEWPORTS {
            let mut h = panel(size);
            match name {
                "diff_preview" => choose_marcus_and_skip_one(&mut h),
                "running_client" => click(&mut h, "Simulate a running EVE client"),
                "rollback" => {
                    click(&mut h, "Clone to 4 files");
                    click(&mut h, "Roll back last change");
                }
                _ => {}
            }
            // Keep hover highlights and the pointer out of the goldens.
            h.remove_cursor();
            h.run_steps(3);
            h.snapshot_options(
                format!("card_707/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
