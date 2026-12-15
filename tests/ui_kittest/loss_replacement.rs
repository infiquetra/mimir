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
use mimir::ui::combat_aar::{loss_text_id, LossText};
use mimir::ui::{combat_aar, theme};
use mimir::MimirApp;
use std::cell::Cell;

use crate::harness;

const JITA: i64 = 60003760;
const AMARR: i64 = 60011866;
const GUN: i64 = 2889;
const LINE: egui::Role = egui::Role::TextInput;
const BOX: egui::Role = egui::Role::MultilineTextInput;

/// What happens between the desk's upkeep and the drawing of the view.
#[derive(Clone, Copy, PartialEq)]
enum Between {
    Nothing,
    /// The plan is edited after the sheet was worked out, every frame.
    PlanEdited,
    /// The sheet on hand was worked out for another loss.
    AnotherLossSheet,
}

thread_local! {
    static BETWEEN: Cell<Between> = const { Cell::new(Between::Nothing) };
}

fn between(app: &mut MimirApp) {
    let desk = &mut app.state.loss;
    match BETWEEN.with(Cell::get) {
        Between::Nothing => {}
        Between::PlanEdited => {
            if let Some(record) = desk.bound.as_mut() {
                record.plan.staging = if record.plan.staging == JITA {
                    AMARR
                } else {
                    JITA
                };
            }
        }
        Between::AnotherLossSheet => {
            if let Some(sheet) = desk.sheet.as_ref() {
                let mut other = (**sheet).clone();
                other.report_id += 1;
                desk.sheet = Some(std::sync::Arc::new(other));
            }
        }
    }
}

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
                between(app);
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
    h.state_mut().state.ask_loss(action);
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
    h.state_mut().state.loss.open_for_selected();
    settle(&mut h);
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
    h.state_mut().state.loss.open_for_selected();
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

/// Everything on screen: accessibility labels and values, and painted text.
fn on_screen(h: &Harness<'_, MimirApp>) -> Vec<String> {
    let mut seen = texts(h);
    seen.extend(harness::painter_texts(&h.output().shapes));
    seen
}

/// Type into one of the panel's text boxes, then wait long enough for
/// egui to keep the text as an undo point.
fn type_into(h: &mut Harness<'_, MimirApp>, role: egui::Role, label: &str, text: &str) {
    h.get_by_role_and_label(role, label).click();
    settle(h);
    h.get_by_role_and_label(role, label).type_text(text);
    for _ in 0..80 {
        h.step();
    }
}

/// Replace what a text box holds with `text`.
fn retype(h: &mut Harness<'_, MimirApp>, role: egui::Role, label: &str, text: &str) {
    h.get_by_role_and_label(role, label).click();
    settle(h);
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.step();
    h.get_by_role_and_label(role, label).type_text(text);
    settle(h);
}

/// Focus a text box, press undo and redo, select everything and copy.
/// Returns all that could show earlier text: the screen and the clipboard.
fn undo_and_copy(h: &mut Harness<'_, MimirApp>, role: egui::Role, label: &str) -> Vec<String> {
    h.get_by_role_and_label(role, label).click();
    settle(h);
    let mut seen = Vec::new();
    for modifiers in [
        egui::Modifiers::COMMAND,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    ] {
        for _ in 0..3 {
            h.key_press_modifiers(modifiers, egui::Key::Z);
            h.step();
            seen.extend(on_screen(h));
        }
    }
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.step();
    h.event(egui::Event::Copy);
    h.step();
    seen.extend(copied(h));
    seen.extend(on_screen(h));
    seen
}

fn remembered(h: &Harness<'_, MimirApp>, id: egui::Id) -> bool {
    egui::text_edit::TextEditState::load(&h.ctx, id).is_some()
}

fn text_ids(h: &Harness<'_, MimirApp>) -> [egui::Id; 3] {
    let state = &h.state().state;
    [LossText::Paste, LossText::Insurance, LossText::Note].map(|which| loss_text_id(state, which))
}

/// Bind the demo kill report through the buttons. A fight with no fit
/// attached cannot vouch for the ship, and then the pilot's yes is asked.
fn bind_example(h: &mut Harness<'_, MimirApp>) {
    act(h, Action::Example);
    act(h, Action::Check);
    let confirm = "I confirm this kill report is for this fight";
    if h.query_by_label(confirm).is_some() {
        assert!(disabled(h, "Bind to this fight"));
        h.get_by_label(confirm).click();
        settle(h);
    }
    h.get_by_label("Bind to this fight").click();
    settle(h);
    assert!(h.state().state.loss.bound.is_some(), "the example binds");
    h.fit_contents();
    settle(h);
}

/// #697 review, finding 4: egui keeps a text box's undo history under
/// the box's identity. Once the desk moves to another pilot, loss or
/// mode, nothing typed before can be brought back.
#[test]
fn loss_replacement_undo_and_copy_bring_back_nothing_once_the_desk_moves_on() {
    let mut h = pane((1280.0, 800.0), false);
    settle(&mut h);
    // Both demo pilots hear the demo fight, so each gets a paste box.
    for event in &mut h.state_mut().state.recent_log_events {
        event.listener = None;
    }
    let pilots: Vec<i64> = h
        .state()
        .state
        .characters
        .iter()
        .map(|pilot| pilot.character_id)
        .collect();
    let (aria, marcus) = (pilots[0], pilots[1]);
    assert_eq!(h.state().state.active_character_id, Some(aria));
    let clean = |seen: &[String], canary: &str, stage: &str| {
        for text in seen {
            assert!(
                !text.contains(canary),
                "{stage}: {canary} came back in {text:?}"
            );
        }
    };
    let mut old = Vec::new();

    // Aria types into all three boxes.
    h.state_mut().state.loss.open_for_selected();
    settle(&mut h);
    type_into(&mut h, BOX, "Kill report", "CanaryA paste one");
    type_into(&mut h, BOX, "Kill report", " CanaryA paste two");
    assert!(h.state().state.loss.paste.contains("CanaryA paste two"));
    old.push(text_ids(&h)[0]);
    assert!(remembered(&h, old[0]));
    // The paste box keeps no history at all, even while it is on screen.
    let seen = undo_and_copy(&mut h, BOX, "Kill report");
    assert!(
        h.state().state.loss.paste.contains("CanaryA paste two"),
        "undo did nothing"
    );
    assert!(seen.iter().any(|text| text.contains("CanaryA paste two")));
    bind_example(&mut h);
    type_into(&mut h, LINE, "Insurance line", "CanaryA cover");
    type_into(&mut h, BOX, "Note text", "CanaryA words");
    type_into(&mut h, BOX, "Note text", " CanaryA more");
    old.extend(text_ids(&h));
    assert!(remembered(&h, old[2]) && remembered(&h, old[3]));
    {
        let draft = &h.state().state.loss.bound.as_ref().unwrap().draft;
        assert_eq!(draft.insurance, "CanaryA cover");
        assert_eq!(draft.note, "CanaryA words CanaryA more");
    }
    // Within one loss, undo is ordinary editing.
    h.get_by_role_and_label(BOX, "Note text").click();
    settle(&mut h);
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Z);
    settle(&mut h);
    assert_eq!(
        h.state().state.loss.bound.as_ref().unwrap().draft.note,
        "CanaryA words"
    );

    // Another pilot.
    h.state_mut().state.set_active_character(marcus);
    settle(&mut h);
    for id in &old {
        assert!(!remembered(&h, *id), "history survived the pilot switch");
    }
    h.state_mut().state.loss.open_for_selected();
    settle(&mut h);
    assert!(h.state().state.loss.paste.is_empty());
    let seen = undo_and_copy(&mut h, BOX, "Kill report");
    clean(&seen, "CanaryA", "paste box after the pilot switch");
    assert!(h.state().state.loss.paste.is_empty());
    bind_example(&mut h);
    for (role, label) in [(LINE, "Insurance line"), (BOX, "Note text")] {
        let seen = undo_and_copy(&mut h, role, label);
        clean(&seen, "CanaryA", "request boxes after the pilot switch");
    }
    {
        let draft = &h.state().state.loss.bound.as_ref().unwrap().draft;
        assert_eq!((draft.insurance.as_str(), draft.note.as_str()), ("", ""));
    }

    // The same pilot forgets the loss and binds the same fight again.
    type_into(&mut h, LINE, "Insurance line", "CanaryM cover");
    type_into(&mut h, BOX, "Note text", "CanaryM words");
    let before_forget = text_ids(&h);
    old.extend(before_forget);
    let report = h.state().state.loss.bound.as_ref().unwrap().report_id;
    h.get_by_label("Remove this loss").click();
    settle(&mut h);
    assert!(h.state().state.loss.bound.is_none());
    for id in before_forget {
        assert!(!remembered(&h, id), "history survived forgetting the loss");
    }
    let seen = undo_and_copy(&mut h, BOX, "Kill report");
    clean(&seen, "Canary", "paste box after forgetting");
    bind_example(&mut h);
    assert_eq!(
        h.state().state.loss.bound.as_ref().unwrap().report_id,
        report,
        "the same report, a new loss"
    );
    for (role, label) in [(LINE, "Insurance line"), (BOX, "Note text")] {
        let seen = undo_and_copy(&mut h, role, label);
        clean(&seen, "Canary", "request boxes after forgetting");
    }

    // That pilot leaves the roster.
    type_into(&mut h, BOX, "Note text", "CanaryM again");
    let before_removal = text_ids(&h);
    old.extend(before_removal);
    h.state_mut().state.remove_character(marcus);
    settle(&mut h);
    assert_eq!(h.state().state.active_character_id, Some(aria));
    for id in before_removal {
        assert!(!remembered(&h, id), "history survived the removal");
    }
    h.state_mut().state.loss.open_for_selected();
    settle(&mut h);
    h.fit_contents();
    settle(&mut h);
    // Aria's own stored note is hers to see. Nothing of the other pilot is.
    assert_eq!(
        h.state().state.loss.bound.as_ref().unwrap().draft.note,
        "CanaryA words"
    );
    for (role, label) in [(LINE, "Insurance line"), (BOX, "Note text")] {
        let seen = undo_and_copy(&mut h, role, label);
        clean(&seen, "CanaryM", "after the removal");
        clean(
            &seen,
            "CanaryA more",
            "her own undone text is not history either",
        );
    }

    // Leaving the demo.
    old.extend(text_ids(&h));
    h.state_mut().state.reset_for_mode_switch();
    settle(&mut h);
    for id in &old {
        assert!(!remembered(&h, *id), "history survived leaving the demo");
    }
    clean(&on_screen(&h), "Canary", "after leaving the demo");
}

/// #697 review, findings 2 and 3: a typed line that holds something
/// private is in no preview and no clipboard, and is not kept.
#[test]
fn loss_replacement_unsafe_typed_text_is_never_previewed_copied_or_kept() {
    let mut h = bound((1280.0, 800.0), false, all_quoted);
    let unsafe_lines = [
        // A chat line on the first line of the box.
        "[ 2026.11.28 10:00:05 ] Canary Chat > need reps",
        "2026.11.28 10:00:05 Canary Chat > need reps",
        // Credentials in quotes and brackets.
        "token \"eyJhbGciOiJSUzI1NiJ9.canarypayload.sig\"",
        "('kX9fQ2mZ7pL4vT8wB1nC6yR3dH5jS0aG') canary",
        // Paths: relative, and with spaces.
        "see ../EVE/logs/Canary Fleet",
        "/Users/canary cox/Documents/EVE",
        // The other linked pilot, with the name spaced out.
        "canary FC was marcus  hale",
    ];
    for (role, label, line) in [
        (LINE, "Insurance line", "Insurance:"),
        (BOX, "Note text", "Note:"),
    ] {
        for typed in unsafe_lines {
            retype(&mut h, role, label, typed);
            let state = &h.state().state;
            let record = state.loss.bound.as_ref().unwrap();
            let held = if role == LINE {
                &record.draft.insurance
            } else {
                &record.draft.note
            };
            assert_eq!(held, typed, "the editor holds what was typed");
            let sheet = state.loss.sheet.clone().unwrap();
            assert_eq!(sheet.refused.len(), 1, "{typed}");
            assert!(has(&h, "is not saved or shared: it holds"), "{typed}");
            let text = sheet.request.text.clone();
            assert!(!text.contains(line), "{typed} left a line in\n{text}");
            // The preview on screen is that text, and so is the clipboard.
            assert!(texts(&h).contains(&text));
            h.get_by_label("I read this text and choose to share it")
                .click();
            settle(&mut h);
            h.get_by_label("Copy request").click();
            h.step();
            let clipboard = copied(&h).expect("the request is copied");
            assert_eq!(clipboard, text);
            for canary in ["anary", "eyJ", "kX9f", "..", "/Users", "marcus", "10:00:05"] {
                assert!(
                    !clipboard.contains(canary),
                    "{canary} copied from {typed:?}"
                );
            }
        }
        // A line the pilot may share is previewed and copied.
        retype(&mut h, role, label, "Paid 150m, lost holding the gate");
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
        assert!(
            text.contains(&format!("{line} Paid 150m, lost holding the gate")),
            "{text}"
        );
        assert!(h
            .state()
            .state
            .loss
            .sheet
            .clone()
            .unwrap()
            .refused
            .is_empty());
    }
    // Typed once more and left there, the unsafe line is not what comes
    // back when the loss is opened again.
    retype(&mut h, BOX, "Note text", unsafe_lines[0]);
    h.state_mut().state.loss.open_for_selected();
    settle(&mut h);
    let draft = &h.state().state.loss.bound.as_ref().expect("stored").draft;
    assert_eq!(draft.note, "");
    assert_eq!(draft.insurance, "Paid 150m, lost holding the gate");
    assert!(!on_screen(&h).iter().any(|text| text.contains("Canary")));
}

/// #697 review, finding 1: ticking an amount shares a total and a count,
/// in the preview and on the clipboard.
#[test]
fn loss_replacement_amounts_alone_put_no_name_in_the_preview_or_clipboard() {
    use mimir::combat_aar::loss_replacement::Field;
    let mut h = opened((1280.0, 800.0), false, |_| {});
    act(&mut h, Action::Bind);
    {
        let record = h.state_mut().state.loss.bound.as_mut().expect("bound");
        record.plan.staging = AMARR;
        record.draft.checked = [Field::LossValue, Field::Outlay].into();
    }
    act(&mut h, Action::SavePlan);
    act(&mut h, Action::SaveDraft);
    h.fit_contents();
    settle(&mut h);
    let check = |h: &mut Harness<'static, MimirApp>, stage: &str, expect: &str| {
        let sheet = h.state().state.loss.sheet.clone().unwrap();
        let text = sheet.request.text.clone();
        assert!(text.contains(expect), "{stage}: {text}");
        assert!(
            texts(h).contains(&text),
            "{stage}: the preview is the request"
        );
        h.get_by_label("I read this text and choose to share it")
            .click();
        settle(h);
        h.get_by_label("Copy request").click();
        h.step();
        let clipboard = copied(h).expect("copied");
        assert_eq!(clipboard, text, "{stage}");
        assert_eq!(clipboard.lines().count(), 3, "{stage}: {clipboard}");
        let mut names: Vec<String> = sheet.rows.iter().map(|row| row.name.clone()).collect();
        names.extend(sheet.unpriced.iter().map(|gap| gap.0.clone()));
        names.extend(
            [
                "Rifter",
                "Aria",
                "Voss",
                "Tama",
                "Amarr",
                "Jita",
                sheet.staging_name.as_str(),
            ]
            .map(String::from),
        );
        assert!(names.len() > 8);
        for name in names {
            assert!(
                !clipboard.contains(&name),
                "{stage}: {name} in\n{clipboard}"
            );
        }
    };
    check(&mut h, "before quotes", "Loss value: not priced");
    act(&mut h, Action::Reprice);
    assert!(
        has(&h, "Abyssal Stasis Webifier x1 · Abyssal module"),
        "the panel still names it"
    );
    check(&mut h, "partial depth", " items not priced");
}

/// #697 review, finding 5: a pasted label that reads as an identifier is
/// shown as an unknown item everywhere.
#[test]
fn loss_replacement_identifier_shaped_labels_are_shown_as_unknown_item() {
    let mut h = bound((1280.0, 800.0), false, |paste| {
        *paste = paste.replace(
            "Damage Control II\n",
            "Damage Control II\n#2889\nItem 2889, Qty: 2\ntypeID 438\n",
        );
    });
    assert!(has(&h, "Unknown Item"));
    assert!(has(&h, "Unknown Item x4 · Name not recognised"));
    assert_no_raw_ids(&h);
    for text in on_screen(&h) {
        for canary in ["#2889", "Item 2889", "typeID", "438"] {
            assert!(!text.contains(canary), "{canary} on screen in {text:?}");
        }
    }
    let sheet = h.state().state.loss.sheet.clone().unwrap();
    assert!(sheet.request.text.contains("- Unknown Item x4 (destroyed)"));
    h.get_by_label("Copy Multibuy").click();
    h.step();
    let list = copied(&h).expect("Multibuy copied");
    assert!(
        !list.contains("Unknown") && !list.contains("2889") && !list.contains('#'),
        "{list}"
    );
    h.get_by_label("I read this text and choose to share it")
        .click();
    settle(&mut h);
    h.get_by_label("Copy request").click();
    h.step();
    let request = copied(&h).expect("request copied");
    assert!(request.contains("Unknown Item x4"), "{request}");
    assert!(
        !request.contains("2889") && !request.contains('#'),
        "{request}"
    );
}

/// #697 review, finding 14: nothing is copied before a station is chosen
/// or from a sheet that is older than the plan.
#[test]
fn loss_replacement_multibuy_waits_for_a_station_and_the_current_plan() {
    let mut h = opened((1280.0, 800.0), false, all_quoted);
    act(&mut h, Action::Bind);
    h.state_mut()
        .state
        .loss
        .bound
        .as_mut()
        .unwrap()
        .draft
        .checked = [mimir::combat_aar::loss_replacement::Field::Hull].into();
    act(&mut h, Action::SaveDraft);
    h.fit_contents();
    settle(&mut h);
    assert!(disabled(&h, "Copy Multibuy"));
    h.get_by_label("Copy Multibuy").click();
    h.step();
    assert_eq!(copied(&h), None);
    let reship_at = |h: &mut Harness<'static, MimirApp>, station: i64| {
        h.state_mut()
            .state
            .loss
            .bound
            .as_mut()
            .unwrap()
            .plan
            .staging = station;
        act(h, Action::SavePlan);
        h.get_by_label("Copy Multibuy").click();
        h.step();
        copied(h).expect("copied")
    };
    // No spares in Amarr: all four guns and the hull.
    let amarr = reship_at(&mut h, AMARR);
    assert!(
        amarr.contains("200mm AutoCannon II x4") && amarr.contains("Rifter x1"),
        "{amarr}"
    );
    // Two spare guns and the hull in Jita.
    let jita = reship_at(&mut h, JITA);
    assert!(
        jita.contains("200mm AutoCannon II x2") && !jita.contains("Rifter"),
        "{jita}"
    );
    // The plan moves after the sheet was worked out: the list on hand is
    // for another station, and nothing is copied from it.
    h.get_by_label("I read this text and choose to share it")
        .click();
    settle(&mut h);
    assert!(!disabled(&h, "Copy request"));
    BETWEEN.with(|between| between.set(Between::PlanEdited));
    settle(&mut h);
    assert!(disabled(&h, "Copy Multibuy"));
    assert!(disabled(&h, "Copy request"));
    for label in ["Copy Multibuy", "Copy request"] {
        h.get_by_label(label).click();
        h.step();
        assert_eq!(copied(&h), None, "{label}");
    }
    BETWEEN.with(|between| between.set(Between::Nothing));
    settle(&mut h);
    assert!(!disabled(&h, "Copy Multibuy"));
}

/// #697 review, finding 8: a sheet worked out for another loss is never
/// drawn, so none of its buttons can be pressed.
#[test]
fn loss_replacement_sheet_of_another_loss_is_not_drawn() {
    let mut h = bound((1280.0, 800.0), false, all_quoted);
    assert!(h.query_by_label("Remove this loss").is_some());
    BETWEEN.with(|between| between.set(Between::AnotherLossSheet));
    settle(&mut h);
    assert!(has(&h, "Working out this loss"));
    for label in [
        "Remove this loss",
        "Copy Multibuy",
        "Copy request",
        "Hold these spares",
        "Refresh prices",
    ] {
        assert!(h.query_by_label(label).is_none(), "{label} is drawn");
    }
    BETWEEN.with(|between| between.set(Between::Nothing));
    settle(&mut h);
    assert!(h.query_by_label("Remove this loss").is_some());
}

/// #697 review, finding 7: a stored loss is opened from the list when
/// its fight is no longer in the log.
#[test]
fn loss_replacement_saved_loss_opens_from_the_list_with_an_empty_log() {
    let mut h = bound((1280.0, 800.0), false, all_quoted);
    let kept = h.state().state.loss.bound.clone().unwrap();
    assert!(has(&h, "1 on record"));
    h.get_by_label("Back to report").click();
    settle(&mut h);
    // A restart leaves the log empty and the desk as new.
    h.state_mut().state.recent_log_events.clear();
    h.state_mut().state.loss.forget_pilot();
    settle(&mut h);
    assert!(has(&h, "No combat encounters yet"));
    h.get_by_label("Saved losses").click();
    settle(&mut h);
    assert!(has(&h, "No fight is in this session's log"));
    assert!(has(&h, "No kill report"));
    assert!(
        h.query_by_label("Check kill report").is_none(),
        "nothing to bind to"
    );
    h.get_by_role_and_label(egui::Role::ComboBox, "Saved losses")
        .click();
    settle(&mut h);
    h.get_by_label("Rifter · 2026.11.28 10:01:36").click();
    settle(&mut h);
    assert_eq!(h.state().state.loss.bound.as_ref(), Some(&kept));
    assert!(has(&h, "Bound"));
    assert!(has(&h, "Rifter · 2026.11.28 10:01:36"));
    assert!(has(&h, "Lost holding the gate for the fleet"));
    assert_no_raw_ids(&h);
}

#[cfg(target_os = "linux")]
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
