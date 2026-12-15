//! Card #696 doctrine self-check: AccessKit contracts for the pilot's
//! readiness matrix and the organizer's seat tally, plus Linux pixel
//! goldens under `tests/snapshots/card_696/`. Fixtures use three invented
//! pilots against the bundled catalogues and the pinned demo clock.

use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::{
    app::{
        doctrine_check::{audit, Secret},
        fit_training::{FitTraining, PilotSnapshot},
        state::{AppState, LoadState, View},
    },
    esi::models::{CharacterAttributes, CharacterSkills, Skill},
    fitting::{
        doctrine::{DoctrinePack, ReadinessTier, ReplyToken},
        dogma_catalogue::shared_bundled_dogma,
    },
    names::{sde::Sde, FittingTypes, NameResolver},
    pantry::{
        indexer::{PantryItem, StockKey},
        readiness::{Reservation, StationPlan},
        PantrySnapshot,
    },
    skills::training::cumulative_sp,
    storage::repositories::CharacterRow,
};
use std::{collections::BTreeMap, sync::Arc};

const STAGING: i64 = 60003760;
const PACK: &str = "# Doctrine: Shield brawl\n# Revision: 3\n\
    # Staging: Jita IV - Moon 4\n# Form-up: 2026-11-29T19:00:00Z\n\
    # Role: Tackle x3\n[Rifter, Tackle]\nDamage Control II\n\n\
    [Slasher, Tackle alternate]\nDamage Control II\n\
    # Role: Scout x1\n[Rifter, Scout]\n";
const PILOTS: [(i64, &str); 3] = [(1, "Vale"), (2, "Sol"), (3, "Rook")];

fn item(owner: i64, id: i64, kind: i64, quantity: i64) -> PantryItem {
    PantryItem {
        character_id: owner,
        item_id: id,
        type_id: kind,
        location_id: STAGING,
        quantity,
        location_type: "station".into(),
        location_flag: "Hangar".into(),
        ..Default::default()
    }
}

fn names() -> NameResolver {
    let mut names = NameResolver::new();
    names.insert_with_category(STAGING, "Jita IV - Moon 4".into(), "station".into());
    names
}

/// Vale holds the whole Tackle fit and has the skills. Sol lacks the
/// module. Rook holds the stock but is one level short on every skill.
fn checked() -> AppState {
    checked_pack(PACK)
}

fn checked_pack(text: &str) -> AppState {
    let types = FittingTypes::shared_bundled().unwrap();
    let dogma = shared_bundled_dogma().unwrap();
    let sde = Sde::load_bundled().unwrap();
    let plan = DoctrinePack::parse(text, &types).unwrap();
    let mut state = AppState::new(true);
    for (id, name) in PILOTS {
        state.characters.push(CharacterRow {
            character_id: id,
            name: name.into(),
            is_active: id == 1,
            ..Default::default()
        });
    }
    state.active_character_id = Some(1);
    let mut stock = PantrySnapshot::new(
        vec![
            item(1, 101, 587, 1),
            item(1, 102, 2048, 1),
            item(2, 201, 587, 1),
            item(3, 301, 587, 1),
            item(3, 302, 2048, 4),
        ],
        vec![],
    );
    let now = state.now_utc().timestamp();
    stock
        .observed
        .extend(PILOTS.iter().map(|(id, _)| (*id, now - 60)));
    state.pantry = LoadState::Ready(stock);
    state.station_ledger = Some(Vec::new());

    let mut wanted = BTreeMap::new();
    for entry in plan.fits() {
        let saved = entry.fit.to_character_fitting();
        let needs = FitTraining::for_fit("x", &saved, Some(&entry.fit), &sde, &dogma);
        for skill in needs.requirements.entries {
            let level = wanted.entry(skill.skill_id).or_insert(0);
            *level = (*level).max(skill.target_level);
        }
    }
    let mut pilots = BTreeMap::new();
    for (id, _) in PILOTS {
        let skills = wanted
            .iter()
            .map(|(&skill_id, &level)| {
                let level = if id == 3 { level - 1 } else { level };
                let rank = sde.skill(skill_id).map_or(1, |s| s.rank);
                Skill {
                    skill_id,
                    trained_skill_level: level,
                    active_skill_level: level,
                    skillpoints_in_skill: cumulative_sp(rank, level).unwrap_or(0),
                }
            })
            .collect();
        pilots.insert(
            id,
            PilotSnapshot {
                skills: Some(CharacterSkills {
                    skills,
                    ..Default::default()
                }),
                queue: Some(vec![]),
                attributes: Some(CharacterAttributes {
                    intelligence: 20,
                    memory: 20,
                    perception: 20,
                    willpower: 20,
                    charisma: 20,
                    ..Default::default()
                }),
            },
        );
    }
    state.doctrine.pilots = pilots;
    state.doctrine.pilots_at = now;
    let result = audit(&state, &plan, &sde, &dogma, &types, &names());
    let doctrine = &mut state.doctrine;
    doctrine.open = true;
    doctrine.selected = Some((0, 2));
    doctrine.reply.role = Some("Tackle".into());
    doctrine.secret = Some(Secret::new([9; 32]));
    doctrine.audit = Some(Arc::new(result));
    doctrine.pack = Some(Arc::new(plan));
    state
}

fn reply(plan: &DoctrinePack, role: &str, tier: ReadinessTier, who: u8, now: i64) -> String {
    ReplyToken::issue(plan, role, tier, &[who; 32], now, None)
        .unwrap()
        .render()
}

/// The same state with the plan pinned and two distinct replies for three
/// Tackle seats.
fn organized() -> AppState {
    let mut state = checked();
    let now = state.now_utc().timestamp();
    let plan = state.doctrine.pack.as_deref().unwrap().clone();
    let tally = &mut state.doctrine.organizer.tally;
    tally.pin(plan.clone()).unwrap();
    for (tier, who) in [(ReadinessTier::Ready, 1), (ReadinessTier::SkillGap, 2)] {
        tally
            .accept(&reply(&plan, "Tackle", tier, who, now), now)
            .unwrap();
    }
    state
}

fn personal(size: (f32, f32)) -> Harness<'static, AppState> {
    personal_state(size, checked())
}

fn personal_state(size: (f32, f32), state: AppState) -> Harness<'static, AppState> {
    let names = names();
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, state| mimir::ui::fittings::show_doctrine_check(ui, state, &names),
            state,
        )
}

/// Drag across a label as a pilot selecting its text would, then press the
/// keyboard copy shortcut. Returns whatever reached the clipboard.
fn select_and_copy(h: &mut Harness<'_, AppState>, label: &str) -> Option<String> {
    let rect = h.get_by_label(label).rect();
    h.drag_at(rect.left_center() + egui::vec2(1.0, 0.0));
    h.step();
    h.hover_at(rect.center());
    h.step();
    h.drop_at(rect.right_center() - egui::vec2(1.0, 0.0));
    h.step();
    h.event(egui::Event::Copy);
    h.step();
    copied(h)
}

/// Another plan's claim on one pilot's stock, as the station planner
/// would hold it.
fn reservation(pilot: i64, kind: i64) -> Reservation {
    Reservation {
        plan: StationPlan {
            pilot,
            number: 1,
            destination: STAGING,
            copies: 1,
            hull: kind,
            per_copy: BTreeMap::from([(kind, 1)]),
            ..Default::default()
        },
        claims: BTreeMap::from([(
            StockKey {
                kind,
                owner: pilot,
                station: STAGING,
            },
            1,
        )]),
    }
}

fn organizer(size: (f32, f32)) -> Harness<'static, AppState> {
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(mimir::ui::corporation::show_doctrine_tally, organized())
}

fn copied(h: &Harness<'_, AppState>) -> Option<String> {
    h.output()
        .platform_output
        .commands
        .iter()
        .find_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        })
}

fn assert_no_raw_ids(h: &Harness<'_, AppState>) {
    for text in harness::painter_texts(&h.output().shapes) {
        assert!(!harness::contains_raw_eve_id(&text), "raw id in {text:?}");
        assert!(!text.contains("60003760"), "station number in {text:?}");
    }
}

#[test]
fn fleet_fit_check_personal_audit_labels_shortfall_and_opt_in_reply() {
    let mut h = personal((1280., 800.));
    h.run_steps(2);
    for label in [
        "Doctrine self-check · Shield brawl",
        "Recheck pilots",
        "Refresh from EVE",
        "Vale",
        "Sol",
        "Rook",
        "Rifter / Slasher",
        "Missing 1 item",
        "Sol · Tackle",
        "Missing 1 unit at Jita IV - Moon 4",
        "Copy Multibuy shortfall",
        "Damage Control II x1",
        "Skills trained",
        "Readiness reply",
        "Best linked pilot",
    ] {
        h.get_by_label(label);
    }
    // One tile and at least one matrix cell per tier.
    assert!(h.query_all_by_label("Ready to undock").count() >= 3);
    assert_eq!(h.query_all_by_label_contains("Skill gap ").count(), 2);
    assert_no_raw_ids(&h);

    h.get_by_label("Copy Multibuy shortfall").click();
    h.step();
    assert_eq!(copied(&h).as_deref(), Some("Damage Control II x1"));

    // Refreshing from EVE is off in demo mode: the pilots are bundled.
    h.get_by_label("Refresh from EVE").click();
    h.run_steps(2);
    assert_eq!(h.state().doctrine.action, None);

    // The preview is the exact text of the allowlisted token.
    let token = h.state_mut().doctrine_reply().unwrap();
    assert_eq!(token.readiness_tier, ReadinessTier::Ready);
    let text = token.render();
    h.get_by_label(&text);
    for (_, name) in PILOTS {
        assert!(!text.contains(name));
    }
    assert!(!text.contains("Jita") && !text.contains("60003760"));

    // Copying needs explicit consent first.
    h.get_by_label("Copy reply token").click();
    h.step();
    assert_eq!(copied(&h), None);
    // Selecting the preview and pressing the copy shortcut is not a way
    // around that. The same gesture does copy an ordinary label, so the
    // gesture itself works here.
    assert_eq!(select_and_copy(&mut h, &text), None);
    assert_eq!(
        select_and_copy(&mut h, "Best linked pilot").as_deref(),
        Some("Best linked pilot")
    );
    h.run_steps(2);
    assert_eq!(h.state().doctrine.action, None);
    h.get_by_label("I read this text and choose to share it")
        .click();
    h.run_steps(2);
    // Consent given, the preview is still copied only by its button.
    assert_eq!(select_and_copy(&mut h, &text), None);
    // Frames pass: the reply agreed to stays word for word the same.
    h.run_steps(5);
    assert!(h.state().doctrine.reply.consent);
    h.get_by_label(&text);
    h.get_by_label("Copy reply token").click();
    h.step();
    assert_eq!(copied(&h), Some(text.clone()));
    // The copy is the opt-in the shell acts on.
    assert_eq!(
        h.state().doctrine.action,
        Some(mimir::app::doctrine_check::Action::Shared)
    );
    h.state_mut().doctrine.action = None;

    // Changing what would be shared withdraws the consent.
    h.get_by_label("Withdraw from this plan").click();
    h.run_steps(2);
    assert!(!h.state().doctrine.reply.consent);
    let withdrawn = h.state_mut().doctrine_reply().unwrap();
    assert_eq!(withdrawn.readiness_tier, ReadinessTier::Withdrawn);
    assert!(withdrawn.expires_at > token.expires_at);
    h.get_by_label(&withdrawn.render());
    h.get_by_label("Copy reply token").click();
    h.step();
    assert_eq!(copied(&h), None);
    assert_eq!(select_and_copy(&mut h, &withdrawn.render()), None);

    // Another pilot's cell shows that pilot's own result.
    h.query_all_by_label_contains("Skill gap ")
        .next()
        .unwrap()
        .click();
    h.run_steps(2);
    h.get_by_label("Rook · Tackle");
    h.get_by_label("Stock ready at Jita IV - Moon 4");

    // A reservation changes under the open panel. The result on screen no
    // longer matches what this machine holds, so it is not drawn.
    h.state_mut().station_ledger = Some(vec![reservation(1, 587)]);
    h.run_steps(2);
    h.get_by_label("Checking linked pilots");
    assert!(h.query_by_label("Readiness reply").is_none());
    assert!(h.query_by_label("Ready to undock").is_none());
    // No tier can be shared from it. Withdrawing still needs none.
    assert_eq!(
        h.state_mut().doctrine_reply().map(|t| t.readiness_tier),
        Some(ReadinessTier::Withdrawn)
    );
    h.state_mut().doctrine.reply.withdraw = false;
    assert!(h.state_mut().doctrine_reply().is_none());
}

#[test]
fn fleet_fit_check_unknown_items_are_listed_one_by_one_and_claim_nothing() {
    let pack = "# Doctrine: Shield brawl\n# Revision: 3\n\
        # Staging: Jita IV - Moon 4\n# Role: Tackle x3\n[Rifter, Tackle]\n\
        No Such Module\nDamage Control II\nAnother Mystery Part\nNo Such Module\n";
    let mut state = checked_pack(pack);
    state.doctrine.selected = Some((0, 1));
    let mut h = personal_state((1280., 800.), state);
    h.run_steps(2);
    h.get_by_label("Vale · Tackle");
    for label in [
        "Fit has items missing from the item catalogue",
        "Fit line 2 is not in the item catalogue · No Such Module",
        "Fit line 4 is not in the item catalogue · Another Mystery Part",
        "Fit line 5 is not in the item catalogue · No Such Module",
    ] {
        h.get_by_label(label);
    }
    // Every pilot is Unknown for this fit, and there is nothing to share.
    assert_eq!(h.query_all_by_label("Unknown").count(), 4);
    assert!(h.query_by_label("Ready to undock").is_some());
    h.get_by_label("No readiness to report for this role yet");
    assert!(h.query_by_label("Copy reply token").is_none());
    assert_no_raw_ids(&h);
}

#[test]
fn fleet_fit_check_organizer_tally_keeps_replies_apart_from_local_checks() {
    let mut h = organizer((1280., 800.));
    h.run_steps(2);
    for label in [
        "Fleet doctrine readiness",
        "Shield brawl",
        "Form-up 2026-11-29 19:00 UTC",
        "Self-reported replies · not verified",
        "1 ready · 1 preparing · 1 vacant of 3",
        "0 ready · 0 preparing · 1 vacant of 1",
        "Checked on this machine · your linked pilots",
        "Tackle · 1 of 3 linked pilots ready to undock",
        "Scout · 2 of 3 linked pilots ready to undock",
        "Discord summary preview",
        "Copy Discord summary",
        "Copy plan file",
    ] {
        h.get_by_label(label);
    }
    assert_no_raw_ids(&h);

    // A duplicate paste is refused and one seat stays vacant.
    let now = h.state().now_utc().timestamp();
    let plan = h.state().doctrine.pack.as_deref().unwrap().clone();
    let duplicate = reply(&plan, "Tackle", ReadinessTier::Ready, 1, now);
    h.state_mut().doctrine.organizer.reply = duplicate;
    h.run_steps(2);
    h.get_by_label("Add reply").click();
    h.run_steps(2);
    h.get_by_label("Reply already counted. Nothing was added.");
    h.get_by_label("1 ready · 1 preparing · 1 vacant of 3");
    assert_eq!(h.state().doctrine.organizer.tally.replies(), 2);

    // A reply for an edited fit is refused the same way.
    let edited = DoctrinePack::parse(
        &PACK.replace("Damage Control II", "Damage Control I"),
        &FittingTypes::shared_bundled().unwrap(),
    )
    .unwrap();
    h.state_mut().doctrine.organizer.reply = reply(&edited, "Tackle", ReadinessTier::Ready, 3, now);
    h.run_steps(2);
    h.get_by_label("Add reply").click();
    h.run_steps(2);
    h.get_by_label("Reply is for a different plan revision. Ask for a fresh reply.");
    h.get_by_label("1 ready · 1 preparing · 1 vacant of 3");

    // A responder withdraws, and their earlier Ready reply is pasted again.
    let leave = reply(&plan, "Tackle", ReadinessTier::Withdrawn, 1, now + 60);
    for (text, notice) in [
        (leave, "Reply updated · earlier answer replaced"),
        (
            reply(&plan, "Tackle", ReadinessTier::Ready, 1, now),
            "An earlier reply from this responder. Their later reply stays. Nothing was added.",
        ),
    ] {
        h.state_mut().doctrine.organizer.reply = text;
        h.run_steps(2);
        h.get_by_label("Add reply").click();
        h.run_steps(2);
        h.get_by_label(notice);
        h.get_by_label("0 ready · 1 preparing · 2 vacant of 3");
    }
    h.get_by_label("0 expired and 1 withdrawn replies are not counted");

    // The copied summary carries plan names and counts only.
    h.get_by_label("Copy Discord summary").click();
    h.step();
    let summary = copied(&h).unwrap();
    assert!(
        summary.contains("Tackle · 3 seats · Rifter (or Slasher) · 0 ready, 1 preparing, 2 vacant")
    );
    for (_, name) in PILOTS {
        assert!(!summary.contains(name));
    }

    // A reservation changes while the check panel is closed. The counts
    // from that check are no longer current, so they are not shown.
    assert!(!h.state().doctrine.busy());
    h.state_mut().doctrine.open = false;
    h.state_mut().station_ledger = Some(vec![reservation(1, 587)]);
    h.run_steps(2);
    h.get_by_label("Run the doctrine self-check in Fittings for this revision");
    assert!(h
        .query_by_label("Tackle · 1 of 3 linked pilots ready to undock")
        .is_none());
    assert!(h
        .query_by_label_contains("linked pilots ready to undock")
        .is_none());
    // The self-reported replies are unaffected.
    h.get_by_label("0 ready · 1 preparing · 2 vacant of 3");

    h.get_by_label("Unpin plan").click();
    h.run_steps(2);
    h.get_by_label("Doctrine pack to pin");
    assert!(h
        .query_by_label("Self-reported replies · not verified")
        .is_none());
}

#[test]
fn fleet_fit_check_demo_opens_from_fit_actions_and_checks_the_example() {
    harness::warm_shared_catalogues();
    let mut app = harness::shell_harness(harness::demo_app(), (1280., 800.));
    harness::show_view(&mut app, View::Fittings);
    let pilot = app.state().state.active_character_id;
    app.get_by_label("Fit actions").click();
    app.run_steps(3);
    app.get_by_label("Doctrine self-check").click();
    app.run_steps(3);
    app.get_by_label("Use example pack").click();
    app.run_steps(3);
    app.get_by_label("Check doctrine").click();
    app.run_steps(4);
    app.get_by_label("Doctrine self-check · Frigate screen");
    app.get_by_label("Rifter / Slasher");
    assert!(app.state().state.doctrine_current().is_some());
    assert_eq!(app.state().state.active_character_id, pilot);
    app.get_by_label("Close doctrine check").click();
    app.run_steps(3);
    app.get_by_label("Saved fittings");

    harness::show_view(&mut app, View::Corporation);
    app.get_by_label("Fleet doctrine readiness");
    app.get_by_label("Doctrine pack to pin");
}

/// Pixel goldens anchored on Linux, one per view and viewport.
#[cfg(target_os = "linux")]
#[test]
fn fleet_fit_check_card_696_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_696 doctrine snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        for (name, mut h) in [("personal", personal(size)), ("organizer", organizer(size))] {
            h.run_steps(2);
            h.snapshot_options(
                format!("card_696/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
