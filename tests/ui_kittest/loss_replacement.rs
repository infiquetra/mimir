//! Card #697 loss replacement: the panel that turns a lost ship into a
//! station-aware buy list and a reimbursement request the pilot shares
//! by hand. AccessKit contracts for the import gate, the priced sheet
//! and the consent-gated copy, plus Linux pixel goldens under
//! `tests/snapshots/card_697/`. The demo app has no backends: rendering
//! proves the offline contract (no network, no disk) by construction.

use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::Harness;
use mimir::app::loss_replacement::{self, Action, World};
use mimir::app::state::{AarTab, LoadState};
use mimir::fitting::dogma_catalogue::shared_bundled_dogma;
use mimir::names::{fitting_types::FittingTypes, resolver::NameResolver};
use mimir::pantry::indexer::PantryItem;
use mimir::pantry::PantrySnapshot;
use mimir::ui::{combat_aar, theme};
use mimir::MimirApp;

use crate::harness;

const JITA: i64 = 60003760;
const GUN: i64 = 2889;

/// The combat report pane as the shell runs it: the loss desk's upkeep,
/// then the view. `scroll` wraps it as the shell does; without it the
/// pane can be measured at its full height.
fn pane(size: (f32, f32), scroll: bool) -> Harness<'static, MimirApp> {
    let resolver = NameResolver::new();
    let types = FittingTypes::shared_bundled().expect("bundled fitting types");
    let dogma = shared_bundled_dogma().expect("bundled dogma");
    Harness::builder()
        .with_context_setup(theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, app: &mut MimirApp| {
                let world = World {
                    names: &app.resolver,
                    types: &types,
                };
                loss_replacement::drain(&mut app.state, &world, None);
                let mut show = |ui: &mut egui::Ui| {
                    combat_aar::show(
                        ui,
                        &mut app.state,
                        &resolver,
                        Some(&types),
                        Some(&dogma),
                        None,
                    );
                };
                if scroll {
                    egui::ScrollArea::vertical().show(ui, show);
                } else {
                    show(ui);
                }
            },
            harness::demo_app(),
        )
}

fn settle(h: &mut Harness<'_, MimirApp>) {
    for _ in 0..4 {
        h.step();
    }
}

fn act(h: &mut Harness<'_, MimirApp>, action: Action) {
    h.state_mut().state.loss.actions.push(action);
    settle(h);
}

/// Two spare guns in the active pilot's Jita hangar.
fn stock_two_guns(h: &mut Harness<'_, MimirApp>) {
    let state = &mut h.state_mut().state;
    let owner = state.active_character_id.expect("demo pilot");
    let LoadState::Ready(old) = &state.pantry else {
        panic!("demo stock is loaded");
    };
    let mut items = old.items.clone();
    items.push(PantryItem {
        character_id: owner,
        item_id: 720_000_001,
        type_id: GUN,
        location_id: JITA,
        location_flag: "Hangar".into(),
        location_type: "station".into(),
        quantity: 2,
        ..Default::default()
    });
    let mut fresh = PantrySnapshot::new(items, Vec::new());
    fresh.observed = old.observed.clone();
    fresh.revisions = old.revisions.clone();
    state.pantry = LoadState::Ready(fresh);
}

/// Open the panel with the demo kill report pasted. `edit` changes the
/// pasted text before it is checked.
fn opened(
    size: (f32, f32),
    scroll: bool,
    edit: impl FnOnce(&mut String),
) -> Harness<'static, MimirApp> {
    let mut h = pane(size, scroll);
    settle(&mut h);
    stock_two_guns(&mut h);
    h.state_mut().state.loss.open = true;
    act(&mut h, Action::Example);
    edit(&mut h.state_mut().state.loss.paste);
    act(&mut h, Action::Check);
    h
}

/// Bind the checked report, reship at Jita, tick the whole request and
/// read prices.
fn bound(
    size: (f32, f32),
    scroll: bool,
    edit: impl FnOnce(&mut String),
) -> Harness<'static, MimirApp> {
    let mut h = opened(size, scroll, edit);
    act(&mut h, Action::Bind);
    {
        let record = h.state_mut().state.loss.bound.as_mut().expect("bound");
        record.plan.staging = JITA;
        record.draft.checked = mimir::combat_aar::loss_replacement::Field::ALL
            .into_iter()
            .collect();
        record.draft.insurance = "Platinum cover, paid out separately".into();
        record.draft.note = "Lost holding the gate for the fleet".into();
    }
    act(&mut h, Action::SavePlan);
    act(&mut h, Action::SaveDraft);
    act(&mut h, Action::Reprice);
    if !scroll {
        // Tall enough that every control is on screen and can be clicked.
        h.fit_contents();
        settle(&mut h);
    }
    h
}

/// Every part quoted: no abyssal module, and no more drones than are on
/// sale.
fn all_quoted(paste: &mut String) {
    *paste = paste
        .replace("Abyssal Stasis Webifier", "Stasis Webifier II")
        .replace("Warrior II, Qty: 2", "Warrior II, Qty: 1");
}

fn wrong_hull(paste: &mut String) {
    *paste = paste.replace("Destroyed: Rifter", "Destroyed: Punisher");
}

fn texts(h: &Harness<'_, MimirApp>) -> Vec<String> {
    let mut texts = Vec::new();
    for node in h.root().children_recursive() {
        let ak = node.accesskit_node();
        if let Some(label) = ak.label() {
            texts.push(label);
        }
        if let Some(value) = ak.value() {
            texts.push(value);
        }
    }
    texts
}

fn has(h: &Harness<'_, MimirApp>, needle: &str) -> bool {
    texts(h).iter().any(|text| text.contains(needle))
}

fn copied(h: &Harness<'_, MimirApp>) -> Option<String> {
    h.output()
        .platform_output
        .commands
        .iter()
        .find_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        })
}

fn disabled(h: &Harness<'_, MimirApp>, label: &str) -> bool {
    h.get_by_label(label).accesskit_node().is_disabled()
}

fn assert_no_raw_ids(h: &Harness<'_, MimirApp>) {
    let mut seen = harness::painter_texts(&h.output().shapes);
    seen.extend(texts(h));
    for text in seen {
        assert!(!harness::contains_raw_eve_id(&text), "raw id in {text:?}");
        for id in ["60003760", "90000001", "90000002", "2889", "47702"] {
            assert!(!text.contains(id), "game identifier in {text:?}");
        }
    }
}

#[test]
fn loss_replacement_opens_from_the_fit_tab_and_returns() {
    let mut h = pane((1280.0, 800.0), true);
    settle(&mut h);
    h.state_mut().state.combat_aar.tab = AarTab::FitComparison;
    settle(&mut h);
    h.get_by_label("Replace this loss").click();
    settle(&mut h);
    assert!(h.state().state.loss.open);
    assert!(has(&h, "Loss replacement"));
    assert!(has(&h, "No kill report"));
    // Nothing to check yet, and no way to bind.
    assert!(disabled(&h, "Check kill report"));
    assert!(h.query_by_label("Bind to this fight").is_none());
    h.get_by_label("Back to report").click();
    settle(&mut h);
    assert!(!h.state().state.loss.open);
    assert!(h.query_by_label("Replace this loss").is_some());
}

#[test]
fn loss_replacement_example_binds_through_the_buttons() {
    let mut h = pane((1280.0, 800.0), true);
    settle(&mut h);
    h.state_mut().state.loss.open = true;
    settle(&mut h);
    h.get_by_label("Use the example").click();
    settle(&mut h);
    h.get_by_label("Check kill report").click();
    settle(&mut h);
    assert!(has(&h, "Does it match this fight?"));
    assert!(h
        .query_by_label("I confirm this kill report is for this fight")
        .is_none());
    h.get_by_label("Bind to this fight").click();
    settle(&mut h);
    assert!(h.state().state.loss.bound.is_some());
    assert!(has(&h, "Bound"));
    for label in [
        "Loss value",
        "Due now",
        "Units to buy",
        "Not priced",
        "Reship as",
    ] {
        assert!(has(&h, label), "missing {label}");
    }
    assert_no_raw_ids(&h);
}

#[test]
fn loss_replacement_mismatched_report_is_gated_until_the_pilot_confirms() {
    let mut h = opened((1280.0, 800.0), true, wrong_hull);
    assert!(has(&h, "does not clearly belong to this fight"));
    assert!(has(&h, "Differs"));
    assert!(disabled(&h, "Bind to this fight"));
    // A click on the disabled button binds nothing.
    h.get_by_label("Bind to this fight").click();
    settle(&mut h);
    assert!(h.state().state.loss.bound.is_none());
    h.get_by_label("I confirm this kill report is for this fight")
        .click();
    settle(&mut h);
    assert!(!disabled(&h, "Bind to this fight"));
    h.get_by_label("Bind to this fight").click();
    settle(&mut h);
    assert!(h.state().state.loss.bound.is_some());
}

#[test]
fn loss_replacement_sheet_names_what_is_unquoted_and_never_shows_it_free() {
    let h = bound((1280.0, 800.0), false, |_| {});
    for needle in [
        "Abyssal Stasis Webifier x1 · Abyssal module · contracts only",
        "Warrior II x1 · Not enough on sale here",
        "None of these is counted as costing nothing",
        "cannot go in a Multibuy list",
        "At least ",
        "Jita IV - Moon 4 - Caldari Navy Assembly Plant",
    ] {
        assert!(has(&h, needle), "missing {needle:?} in {:?}", texts(&h));
    }
    for free in ["0 ISK", "0.00 ISK", "Free"] {
        assert!(
            !texts(&h).iter().any(|text| text.trim() == free),
            "{free:?} shown as a price"
        );
    }
    // The card example on screen: four guns needed, two spares, two to buy.
    let sheet = h.state().state.loss.sheet.clone().expect("sheet");
    let guns = sheet
        .rows
        .iter()
        .find(|row| row.name == "200mm AutoCannon II")
        .unwrap();
    assert_eq!(
        (guns.required, guns.netting.spares, guns.netting.net_to_buy),
        (4, 2, 2)
    );
    assert!(h
        .query_by_label("200mm AutoCannon II recovered and back in the hangar")
        .is_some());
    assert!(h
        .query_by_label("200mm AutoCannon II recovered and kept elsewhere")
        .is_some());
    assert_no_raw_ids(&h);
}

#[test]
fn loss_replacement_multibuy_copy_is_station_stock_aware() {
    let mut h = bound((1280.0, 800.0), false, all_quoted);
    assert!(!has(&h, "cannot go in a Multibuy list"));
    h.get_by_label("Copy Multibuy").click();
    h.step();
    let list = copied(&h).expect("Multibuy copied");
    assert!(list.contains("200mm AutoCannon II x2"), "{list}");
    assert!(
        !list.contains("Rifter"),
        "the hull is in the hangar: {list}"
    );
    assert!(
        !list.contains("ISK") && !list.contains("60003760"),
        "{list}"
    );
}

#[test]
fn loss_replacement_request_copy_needs_consent_and_cannot_be_selected_out() {
    let mut h = bound((1280.0, 800.0), false, all_quoted);
    let text = h
        .state()
        .state
        .loss
        .sheet
        .clone()
        .unwrap()
        .request
        .text
        .clone();
    assert!(text.starts_with("Ship replacement request\n"), "{text}");
    assert!(has(&h, "Lost holding the gate for the fleet"));
    assert!(disabled(&h, "Copy request"));
    // A click on the disabled button copies nothing.
    h.get_by_label("Copy request").click();
    h.step();
    assert_eq!(copied(&h), None);
    // Dragging across the preview and pressing copy copies nothing: the
    // preview cannot be selected.
    let preview = h.get_by_label_contains("Ship replacement request").rect();
    h.drag_at(preview.left_top() + egui::vec2(2.0, 2.0));
    h.step();
    h.hover_at(preview.center());
    h.step();
    h.drop_at(preview.right_bottom() - egui::vec2(2.0, 2.0));
    h.step();
    h.event(egui::Event::Copy);
    h.step();
    assert_eq!(copied(&h), None);
    // Consent enables the button, and the button copies the previewed text.
    h.get_by_label("I read this text and choose to share it")
        .click();
    settle(&mut h);
    assert!(!disabled(&h, "Copy request"));
    h.get_by_label("Copy request").click();
    h.step();
    assert_eq!(copied(&h).as_deref(), Some(text.as_str()));
    // Unticking a field changes the text, which withdraws the consent
    // and takes the field out of the preview.
    h.get_by_label("My note").click();
    settle(&mut h);
    let narrower = h
        .state()
        .state
        .loss
        .sheet
        .clone()
        .unwrap()
        .request
        .text
        .clone();
    assert!(!narrower.contains("Lost holding the gate"), "{narrower}");
    assert!(!has(&h, "Note: Lost holding the gate"));
    assert!(disabled(&h, "Copy request"));
    assert_eq!(h.state().state.loss.consent, None);
}

#[test]
fn loss_replacement_pixel_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_697 pixel snapshots") {
        return;
    }
    harness::warm_shared_catalogues();
    let mut results = egui_kittest::SnapshotResults::default();
    let mut shoot = |mut h: Harness<'static, MimirApp>, name: String| {
        h.run();
        h.snapshot_options(name, &harness::snapshot_options());
        results.extend(h.take_snapshot_results());
    };
    for size in harness::VIEWPORTS {
        let tag = format!("{}x{}", size.0 as u32, size.1 as u32);
        shoot(
            bound(size, true, all_quoted),
            format!("card_697/complete_{tag}"),
        );
        shoot(
            bound(size, true, |_| {}),
            format!("card_697/unquoted_{tag}"),
        );
        shoot(
            opened(size, true, wrong_hull),
            format!("card_697/mismatch_gated_{tag}"),
        );
    }
    // The whole panel at its full height, so the request card is seen.
    shoot(
        bound((1280.0, 800.0), false, |_| {}),
        "card_697/unquoted_full_panel".to_string(),
    );
}
