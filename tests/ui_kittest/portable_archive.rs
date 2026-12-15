//! Tier 1 coverage for the portable archive card (#704). Every state runs on
//! the demo stores held in memory, so no test reads or writes a file or the
//! live database.
use crate::harness;
use egui_kittest::{
    kittest::{NodeT, Queryable},
    Harness,
};
use mimir::app::portable_archive::{Action, Env, Tab};
use mimir::app::state::AppState;
use mimir::names::sde::Sde;
use mimir::storage::portable_archive::{Disk, Target};
use mimir::storage::repositories::CharacterRow;
use std::collections::BTreeSet;
use std::sync::LazyLock;

static SDE: LazyLock<Sde> = LazyLock::new(|| Sde::load_bundled().expect("bundled skills"));
/// No pilot's skill queue was refused. Demo mode never touches `Disk`.
static NOBODY: BTreeSet<i64> = BTreeSet::new();

const ARIA: i64 = 90_000_001;
const MARCUS: i64 = 90_000_002;

/// What the shell does each frame in demo mode.
fn drain(state: &mut AppState) {
    let types = mimir::names::fitting_types::FittingTypes::shared_bundled();
    let dogma = mimir::fitting::dogma_catalogue::shared_bundled_dogma();
    let env = Env {
        pilots: &state.characters,
        sde: &SDE,
        types: types.as_deref(),
        dogma: dogma.as_deref(),
        now: state.now_utc(),
        home: None,
        queue_refused: &NOBODY,
        files: &Disk,
    };
    state.portable_archive.drain_demo(&env);
}

fn state(demo: bool) -> AppState {
    let mut state = AppState::new(demo);
    state.characters = [(ARIA, "Aria Voss"), (MARCUS, "Marcus Hale")]
        .map(|(character_id, name)| CharacterRow {
            character_id,
            name: name.to_string(),
            ..Default::default()
        })
        .to_vec();
    state
}

fn panel(size: (f32, f32)) -> Harness<'static, AppState> {
    let mut h = Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            |ui, state: &mut AppState| {
                drain(state);
                mimir::ui::settings::show_portable_archive(ui, state);
            },
            state(true),
        );
    h.run_steps(3);
    h
}

fn click(h: &mut Harness<'static, AppState>, label: &str) {
    h.get_by_label(label).click();
    h.run_steps(3);
}

fn choose(h: &mut Harness<'static, AppState>, position: &str, pilot: &str) {
    h.get_by_role_and_label(egui::Role::ComboBox, position)
        .click();
    h.run_steps(3);
    click(h, pilot);
}

/// Tick everything and keep the archive in memory.
fn write_all(h: &mut Harness<'static, AppState>) {
    click(h, "Choose items to export");
    click(h, "Select all");
    click(h, "Write archive · 5 items");
}

fn open(h: &mut Harness<'static, AppState>) {
    click(h, "Restore from file");
    click(h, "Open demo archive");
}

/// No label or painted text may carry a pilot's or a game type's number.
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
        for number in [
            "90000", "60003760", "587", "484", "526", "3300", "3392", "3449",
        ] {
            assert!(!text.contains(number), "{text}");
        }
    }
}

#[test]
fn portable_archive_export_preview_lists_every_item_and_replaces_pilot_names() {
    for size in harness::VIEWPORTS {
        let mut h = panel(size);
        for label in ["Portable archive", "Demo · kept in memory", "Export"] {
            h.get_by_label(label);
        }
        // Nothing is read until the pilot asks.
        assert!(h.state().portable_archive.listing.is_none());
        click(&mut h, "Choose items to export");
        for label in [
            "Skill plans",
            "Tackle basics",
            "Frigate gunnery",
            "Hauler basics",
            "Fit variants",
            "Rifter long web",
            // The fit a variant came from is named: its name travels too.
            "Rifter · 2 slots · 1 rolled · from fit Rifter fleet",
            "Session goals",
            "Rifter session goal",
            "2 item types · Jita",
            // The owner of a shared goal is named apart from its pilots.
            "Owner Aria Voss · pilots Aria Voss, Marcus Hale",
        ] {
            h.get_by_label(label);
        }
        // Nothing is ticked for the pilot, and nothing can be written yet.
        assert!(h
            .state()
            .portable_archive
            .listing
            .as_ref()
            .unwrap()
            .selection
            .is_empty());
        assert!(h
            .get_by_label("Nothing ticked")
            .accesskit_node()
            .is_disabled());
        assert!(h.query_by_label_contains("is written as").is_none());

        // One ticked plan involves one pilot.
        click(&mut h, "Hauler basics");
        h.get_by_label("Marcus Hale is written as Pilot 1");
        h.get_by_label("Write archive · 1 item");
        click(&mut h, "Select all");
        h.get_by_label("Aria Voss is written as Pilot 1 · Marcus Hale is written as Pilot 2");
        // What travels as typed is said plainly, and so is what stays.
        h.get_by_label_contains(
            "Written exactly as shown above: every plan name, variant name and fit name.",
        );
        h.get_by_label_contains("Left behind: plan descriptions, fit descriptions, sign-in data");
        assert!(h.query_by_label_contains("Never in the file").is_none());
        assert_clean(&h, size);
        h.check_accessibility();

        click(&mut h, "Write archive · 5 items");
        h.get_by_label("Demo archive kept in memory · 5 items. No file was written.");
        let porter = &h.state().portable_archive;
        let held = porter.demo.as_ref().unwrap().file.as_ref().unwrap();
        let text = String::from_utf8(held.clone()).unwrap();
        assert!(text.contains("Tackle basics") && text.contains("Pilot 2"));
        // "Small guns first" is a demo plan's description. It stays behind.
        for private in [
            "Aria",
            "Marcus",
            "90000001",
            "90000002",
            "scopes",
            "Small guns first",
            "description",
        ] {
            assert!(!text.contains(private), "{private}");
        }
        assert_clean(&h, size);
    }
}

#[test]
fn portable_archive_restore_needs_an_explicit_pilot_for_every_archive_pilot() {
    for size in harness::VIEWPORTS {
        let mut h = panel(size);
        write_all(&mut h);
        open(&mut h);
        for label in [
            "5 items from 2 pilots · the checksum matches the file contents",
            "Owner Pilot 1 · pilots Pilot 1, Pilot 2",
            "Rifter · 2 slots · 1 rolled · from fit Rifter fleet",
            "Who receives each pilot's items",
            "2 skill plans · 1 fit variant · 1 session goal",
            "1 skill plan · 1 session goal",
            "Close archive",
        ] {
            h.get_by_label(label);
        }
        // Two pilots here, two in the archive, and still nothing is chosen.
        let opened = h.state().portable_archive.opened.as_ref().unwrap();
        assert_eq!(opened.mapping, [Target::Unset, Target::Unset]);
        assert!(opened.preview.is_none());
        let gate = h.get_by_label("Choose every pilot to preview");
        assert!(gate.accesskit_node().is_disabled());
        assert!(h.query_by_label("Will be added").is_none());

        // One choice is not enough to preview.
        choose(&mut h, "Pilot 1", "Aria Voss");
        let opened = h.state().portable_archive.opened.as_ref().unwrap();
        assert_eq!(opened.mapping, [Target::Pilot(ARIA), Target::Unset]);
        assert!(opened.preview.is_none() && h.state().portable_archive.action.is_none());
        h.get_by_label("Choose every pilot to preview");

        // The same pilot twice is refused in words.
        choose(&mut h, "Pilot 2", "Aria Voss");
        h.get_by_label("Give each archive pilot a different pilot.");
        assert!(h
            .state()
            .portable_archive
            .opened
            .as_ref()
            .unwrap()
            .preview
            .is_none());
        h.get_by_label("Choose every pilot to preview");

        choose(&mut h, "Pilot 2", "Marcus Hale");
        assert!(h
            .query_by_label("Give each archive pilot a different pilot.")
            .is_none());
        h.get_by_label("Name in use · will be added as Tackle basics (imported)");
        assert_eq!(h.query_all_by_label("Will be added").count(), 4);
        h.get_by_label("4 to add · 1 to add under a new name");
        assert_clean(&h, size);
        h.check_accessibility();

        // Closing the archive restores nothing.
        let fresh = |h: &Harness<'static, AppState>| {
            let demo = h.state().portable_archive.demo.as_ref().unwrap();
            mimir::storage::repositories::list_skill_plans(&demo.fresh, ARIA)
                .unwrap()
                .len()
        };
        assert_eq!(fresh(&h), 1);
        click(&mut h, "Close archive");
        assert!(h.state().portable_archive.opened.is_none());
        assert_eq!(fresh(&h), 1);

        click(&mut h, "Open demo archive");
        choose(&mut h, "Pilot 1", "Aria Voss");
        choose(&mut h, "Pilot 2", "Marcus Hale");
        click(&mut h, "Restore 5 items");
        h.get_by_label("Restored 5 items. Nothing you already had was changed.");
        assert_eq!(fresh(&h), 3);
        assert_clean(&h, size);

        // The same archive again adds nothing.
        click(&mut h, "Open demo archive");
        choose(&mut h, "Pilot 1", "Aria Voss");
        choose(&mut h, "Pilot 2", "Marcus Hale");
        assert_eq!(h.query_all_by_label("Already here").count(), 5);
        h.get_by_label("5 already here");
        assert!(h
            .get_by_label("Nothing to restore")
            .accesskit_node()
            .is_disabled());

        // Skipping a pilot leaves their items out, in words.
        choose(&mut h, "Pilot 2", "Skip this pilot");
        assert_eq!(h.query_all_by_label("Skipped with its pilot").count(), 2);
        assert_eq!(fresh(&h), 3);
    }
}

#[test]
fn portable_archive_rejected_archives_say_why_and_open_nothing() {
    let mut h = panel(harness::VIEWPORTS[0]);
    write_all(&mut h);
    let held = h
        .state()
        .portable_archive
        .demo
        .as_ref()
        .unwrap()
        .file
        .clone()
        .unwrap();
    let text = String::from_utf8(held.clone()).unwrap();
    click(&mut h, "Restore from file");
    let cases: [(Vec<u8>, &str); 6] = [
        (
            held[..held.len() / 2].to_vec(),
            "This file is damaged or incomplete. Nothing was restored.",
        ),
        (
            text.replace("\"version\": 1", "\"version\": 2").into_bytes(),
            "This archive was made by a newer Vardis. Update Vardis to open it. Nothing was restored.",
        ),
        (
            text.replace("Tackle basics", "Tackle basicz").into_bytes(),
            "This archive's checksum does not match its contents. Nothing was restored.",
        ),
        (
            text.replace("\"version\": 1", "\"version\": 1, \"version\": 1")
                .into_bytes(),
            "This file names a field twice. Vardis does not read it. Nothing was restored.",
        ),
        (
            text.replace("\"pilots\": [", "\"character_id\": 1, \"pilots\": [")
                .into_bytes(),
            "This archive holds contents Vardis does not accept. Nothing was restored.",
        ),
        (
            b"{\"hello\": 1}".to_vec(),
            "This file is not a Vardis archive. Nothing was restored.",
        ),
    ];
    for (bytes, message) in cases {
        assert_ne!(bytes, held);
        let state = h.state_mut();
        let types = mimir::names::fitting_types::FittingTypes::shared_bundled();
        let env = Env {
            pilots: &state.characters,
            sde: &SDE,
            types: types.as_deref(),
            dogma: None,
            now: state.now_utc(),
            home: None,
            queue_refused: &NOBODY,
            files: &Disk,
        };
        state.portable_archive.open_bytes(Ok(bytes), &env);
        h.run_steps(3);
        h.get_by_label(message);
        assert!(h.state().portable_archive.opened.is_none());
        assert!(h
            .query_by_label("Who receives each pilot's items")
            .is_none());
        assert!(h.query_by_label("Close archive").is_none());
        assert_clean(&h, harness::VIEWPORTS[0]);
    }
    h.check_accessibility();

    // In demo mode, opening before anything was written explains itself.
    let mut h = panel(harness::VIEWPORTS[0]);
    open(&mut h);
    h.get_by_label("Write a demo archive on the Export tab first. Nothing was restored.");
}

#[test]
fn portable_archive_live_mode_asks_for_a_path_and_reads_nothing_until_asked() {
    // No shell runs here, so a queued action proves the view only asked.
    let mut h = Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(1280.0, 800.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(mimir::ui::settings::show_portable_archive, state(false));
    h.run_steps(3);
    h.get_by_label("Portable archive");
    assert!(h.query_by_label("Demo · kept in memory").is_none());
    let porter = &h.state().portable_archive;
    assert!(porter.action.is_none() && porter.listing.is_none() && porter.demo.is_none());

    h.get_by_label("Choose items to export").click();
    h.run_steps(3);
    let porter = &h.state().portable_archive;
    assert_eq!(porter.action, Some(Action::List));
    assert!(porter.listing.is_none());

    // Restoring starts from a path the pilot types. There is no default.
    h.get_by_label("Restore from file").click();
    h.run_steps(3);
    assert_eq!(h.state().portable_archive.tab, Tab::Restore);
    assert!(h.query_by_label("Open demo archive").is_none());
    assert!(h.state().portable_archive.restore_path.is_empty());
    assert!(h
        .get_by_label("Open archive")
        .accesskit_node()
        .is_disabled());
    h.get_by_role_and_label(egui::Role::TextInput, "Archive file")
        .click();
    h.run_steps(3);
    // Single-key navigation is held off while the path is being typed.
    assert!(h.state().text_input_focused);
    h.get_by_role_and_label(egui::Role::TextInput, "Archive file")
        .type_text("~/Downloads/plans.json");
    h.run_steps(3);
    assert_eq!(
        h.state().portable_archive.restore_path,
        "~/Downloads/plans.json"
    );
    h.state_mut().portable_archive.action = None;
    h.get_by_label("Open archive").click();
    h.run_steps(3);
    assert_eq!(h.state().portable_archive.action, Some(Action::Open));
    assert!(h.state().portable_archive.opened.is_none());
    h.check_accessibility();
}

#[cfg(target_os = "linux")]
#[test]
fn portable_archive_snapshots() {
    if !harness::adapter_available_or_skip("portable archive snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for name in [
        "export_preview",
        "owner_mapping",
        "restore_preview",
        "rejected_archive",
    ] {
        for size in harness::VIEWPORTS {
            let mut h = panel(size);
            write_all(&mut h);
            match name {
                "owner_mapping" => open(&mut h),
                "restore_preview" => {
                    open(&mut h);
                    choose(&mut h, "Pilot 1", "Aria Voss");
                    choose(&mut h, "Pilot 2", "Marcus Hale");
                }
                "rejected_archive" => {
                    click(&mut h, "Restore from file");
                    let state = h.state_mut();
                    let held = state
                        .portable_archive
                        .demo
                        .as_ref()
                        .unwrap()
                        .file
                        .clone()
                        .unwrap();
                    let env = Env {
                        pilots: &state.characters,
                        sde: &SDE,
                        types: None,
                        dogma: None,
                        now: state.now_utc(),
                        home: None,
                        queue_refused: &NOBODY,
                        files: &Disk,
                    };
                    let cut = held[..held.len() / 2].to_vec();
                    state.portable_archive.open_bytes(Ok(cut), &env);
                }
                _ => {}
            }
            // Keep hover highlights and the pointer out of the goldens.
            h.remove_cursor();
            h.run_steps(3);
            h.snapshot_options(
                format!("card_704/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
