//! Session briefing on the Command Deck (#712), through the real
//! shell on bundled demo data. Nothing here reaches a model: demo
//! mode answers in memory, and the refused state is produced by the
//! same local validator a live answer passes through.
use crate::harness;
use egui_kittest::{
    kittest::{NodeT, Queryable},
    Harness,
};
use mimir::ai::session_briefing::{
    parse_briefing_response, validate, Briefing, BriefingError, FocusCode, SessionDigest,
    Transmission,
};
use mimir::app::deadlines::{Action, Kind};
use mimir::app::shell::MimirApp;
use mimir::app::state::{LoadState, View};

/// The demo Command Deck with the active pilot's skill reminders on
/// and three queued levels finishing 8, 45 and 100 minutes after
/// the demo clock, so each window shows a different digest.
fn deck(size: (f32, f32)) -> Harness<'static, MimirApp> {
    harness::warm_shared_catalogues();
    let mut h = harness::shell_harness(harness::demo_app(), size);
    h.run_steps(3);
    let ctx = egui::Context::default();
    let state = &mut h.state_mut().state;
    let now = state.now_utc();
    let pilot = state
        .active_character_id
        .expect("the demo has an active pilot");
    let LoadState::Ready(skills) = &mut state.skills else {
        panic!("the demo seeds a skill queue");
    };
    skills.queue.truncate(3);
    assert_eq!(skills.queue.len(), 3, "the demo queue holds three levels");
    for (item, minutes) in skills.queue.iter_mut().zip([8, 45, 100]) {
        item.finish_date = Some((now + chrono::Duration::minutes(minutes)).to_rfc3339());
    }
    for kind in [Kind::Skill, Kind::Queue] {
        state.deadlines.action = Some(Action::Toggle(pilot, kind, true));
        state.update_deadlines(None, false, &ctx);
    }
    h.run_steps(2);
    h
}

fn open_briefing(h: &mut Harness<'static, MimirApp>) {
    h.get_by_label("Plan tonight").click();
    h.run_steps(3);
    h.get_by_label("Session briefing").click();
    h.run_steps(3);
}

fn digest(h: &Harness<'static, MimirApp>) -> SessionDigest {
    h.state()
        .state
        .session_briefing
        .digest
        .clone()
        .expect("the open panel compiled a digest")
}

/// A model answer that misstates one action in its own words and
/// invents another, as it would land after a live request.
fn refuse(h: &mut Harness<'static, MimirApp>) -> Vec<String> {
    let digest = digest(h);
    let first = &digest.actions[0];
    let answer = serde_json::json!({
        "focus": "clocks_first",
        "bullets": [
            {"action_key": first.key,
             "reason": "Finish in one hour, then refuel the citadel.",
             "due_utc": "2026-11-28T23:59:00Z", "minutes": null,
             "training_minutes": null, "isk": 5_000_000, "shortage_units": null},
            {"action_key": "A99", "reason": "clock_in_window", "due_utc": null,
             "minutes": null, "training_minutes": null, "isk": null,
             "shortage_units": null},
        ],
    })
    .to_string();
    let outcome = validate(
        &parse_briefing_response(&answer).unwrap(),
        &digest,
        "test-model",
    )
    .map_err(BriefingError::Rejected);
    let reasons = match &outcome {
        Err(BriefingError::Rejected(reasons)) => reasons.clone(),
        other => panic!("the validator refuses an invented answer: {other:?}"),
    };
    let b = &mut h.state_mut().state.session_briefing;
    b.transmission = Transmission::after(&outcome);
    b.rejections = reasons.clone();
    h.run_steps(3);
    reasons
}

fn count(h: &Harness<'static, MimirApp>, label: &str) -> usize {
    h.query_all_by_label(label).count()
}

const VERIFIED: &str = "Ranking verified against the digest";
const CLOCKS_FIRST: &str = "Start with the clocks that run out, then the steps that are ready.";
const IN_WINDOW: &str = "Its clock runs out inside this window.";
const STOCK_SHORT: &str = "Stock is short for one copy.";
const DEMO_SENT: &str = "Demo \u{00b7} built on this device, nothing sent";

#[test]
fn session_briefing_offline_digest_for_each_window_before_any_request() {
    for size in harness::VIEWPORTS {
        let mut h = deck(size);
        // The deck is as it was: the briefing sits behind tonight's plan.
        assert!(h.query_by_label("Session briefing").is_none());
        assert!(h.query_by_label("Generate briefing").is_none());
        h.get_by_label("Plan tonight").click();
        h.run_steps(3);
        // The planner still opens first, with the briefing one click away.
        h.get_by_label("Check requirements offline");
        assert!(h.state().state.session_briefing.digest.is_none());
        h.get_by_label("Session briefing").click();
        h.run_steps(3);
        assert!(h.query_by_label("Check requirements offline").is_none());

        // Sixty minutes by default: two skill clocks and stock readiness.
        h.get_by_label("Session digest");
        h.get_by_label("AI briefing");
        h.get_by_label("Next 60 minutes");
        h.get_by_label("Computed on this device");
        h.get_by_label("Nothing sent yet");
        h.get_by_label("Aria Voss · Skills Demo data · Assets Demo data · Industry jobs Demo data");
        h.get_by_label("Skill finish · Gunnery V");
        h.get_by_label("28 Nov 12:08 UTC · in 8 min");
        h.get_by_label("Skill finish · Small Hybrid Turret IV");
        h.get_by_label("28 Nov 12:45 UTC · in 45 min");
        // A saved fit is named by its hull and its place among the
        // fits of that hull. The pilot's own name for it is shown
        // beside it, on this device only.
        h.get_by_label("Fit readiness · Rifter · fit 1");
        h.get_by_label("214 units short");
        h.get_by_label("Aria Voss · Named Demo Brawler on this device · Stock short for one copy");
        h.get_by_label("Fit readiness · Rifter · fit 2");
        h.get_by_label("15 units short");
        h.get_by_label(
            "Aria Voss · Named Mission Runner on this device · Stock short for one copy",
        );
        h.get_by_label("Fit readiness · Rifter · fit 3");
        let sent = digest(&h).prompt_json();
        assert!(sent.contains("Rifter \u{00b7} fit 1"));
        assert!(!sent.contains("Demo Brawler") && !sent.contains("Mission Runner"));
        assert!(!sent.contains("Close-range Rifter"));
        h.get_by_label("Optional · the digest above stands on its own");
        assert_eq!(digest(&h).actions.len(), 5);
        assert_eq!(count(&h, "Confirmed"), 5);

        // Twenty minutes: only the first level is inside the window.
        h.get_by_label("20 min").click();
        h.run_steps(3);
        h.get_by_label("Next 20 minutes");
        h.get_by_label("Skill finish · Gunnery V");
        assert!(h
            .query_by_label("Skill finish · Small Hybrid Turret IV")
            .is_none());
        h.get_by_label("Fit readiness · Rifter · fit 1");
        assert_eq!(digest(&h).actions.len(), 4);

        // Two hours: the third level and the end of the queue join.
        h.get_by_label("120 min").click();
        h.run_steps(3);
        h.get_by_label("Next 120 minutes");
        h.get_by_label("Skill finish · Small Hybrid Turret IV");
        h.get_by_label("Queue ends");
        assert_eq!(count(&h, "28 Nov 13:40 UTC · in 100 min"), 2);
        assert_eq!(digest(&h).actions.len(), 7);
        let keys: Vec<String> = digest(&h).actions.iter().map(|a| a.key.clone()).collect();
        assert_eq!(keys, ["A01", "A02", "A03", "A04", "A05", "A06", "A07"]);
        for key in &keys {
            h.get_by_label(key.as_str());
        }

        // A second pilot joins only when the pilot asks for them.
        assert_eq!(digest(&h).pilots.len(), 1);
        let everyone = h
            .state()
            .state
            .characters
            .iter()
            .map(|c| c.character_id)
            .collect();
        h.state_mut().state.session_briefing.choose_pilots(everyone);
        h.run_steps(3);
        h.get_by_label(
            "Marcus Hale · Skills Demo data · Assets Demo data · Industry jobs Demo data",
        );
        assert_eq!(digest(&h).pilots.len(), 2);

        // Opening, toggling windows and choosing pilots asked for nothing.
        let b = &h.state().state.session_briefing;
        assert!(b.briefing.is_none() && b.rejections.is_empty() && b.error.is_none());
        assert!(!b.in_flight && b.generate_requested.is_none());
        assert!(h.state().state.demo);
        harness::assert_structural(&h, View::Dashboard, size);

        h.get_by_label("Back to dashboard").click();
        h.run_steps(3);
        assert!(h.query_by_label("Session digest").is_none());
        h.get_by_label("Plan tonight");
    }
}

#[test]
fn session_briefing_generate_shows_a_verified_narrative_bound_to_its_digest() {
    for size in harness::VIEWPORTS {
        let mut h = deck(size);
        open_briefing(&mut h);
        assert!(h.query_by_label(VERIFIED).is_none());
        // The call to action works from the keyboard.
        h.get_by_label("Generate briefing").focus();
        h.step();
        h.key_press(egui::Key::Enter);
        h.run_steps(3);
        h.get_by_label(VERIFIED);
        h.get_by_label("Model demo-offline");
        h.get_by_label(DEMO_SENT);
        assert!(h.query_by_label("Nothing sent yet").is_none());
        // The words are this app's own, chosen by checked codes:
        // two skill clocks and one stock line.
        h.get_by_label(CLOCKS_FIRST);
        assert_eq!(count(&h, IN_WINDOW), 2);
        h.get_by_label(STOCK_SHORT);
        // Each bullet repeats its digest row, figures included.
        assert_eq!(count(&h, "Skill finish · Gunnery V"), 2);
        assert_eq!(count(&h, "Fit readiness · Rifter · fit 1"), 2);
        assert_eq!(count(&h, "28 Nov 12:08 UTC · in 8 min"), 2);
        assert_eq!(count(&h, "214 units short"), 2);
        assert_eq!(count(&h, "15 units short"), 1);
        let b = &h.state().state.session_briefing;
        let briefing = b.briefing.as_ref().expect("the demo answered offline");
        assert_eq!(Some(&briefing.digest_sha256), b.digest_sha256.as_ref());
        assert!(!b.in_flight && b.rejections.is_empty());
        harness::assert_structural(&h, View::Dashboard, size);

        // Another window is another digest: the narrative goes.
        h.get_by_label("120 min").click();
        h.run_steps(3);
        assert!(h.query_by_label(VERIFIED).is_none());
        assert!(h.query_by_label(CLOCKS_FIRST).is_none());
        h.get_by_label("Nothing sent yet");
        assert!(h.state().state.session_briefing.briefing.is_none());
        h.get_by_label("Queue ends");
    }
}

#[test]
fn session_briefing_refused_answer_lists_reasons_and_keeps_the_digest() {
    for size in harness::VIEWPORTS {
        let mut h = deck(size);
        open_briefing(&mut h);
        let before = digest(&h);
        let reasons = refuse(&mut h);
        assert_eq!(
            reasons,
            [
                "A01 (Skill finish · Gunnery V): the time does not match the digest.",
                "A01 (Skill finish · Gunnery V): the ISK figure does not match the digest.",
                "A01 (Skill finish · Gunnery V): the reason is not one of the allowed codes.",
                "Bullet 2 cites an action that is not in the digest.",
            ]
        );
        h.get_by_label("Briefing withheld");
        h.get_by_label("4 claims failed the digest check. The actions above are unchanged.");
        h.get_by_label("Sent to your endpoint \u{00b7} answer withheld");
        for reason in &reasons {
            h.get_by_label(reason.as_str());
        }
        // Nothing of the refused answer is shown.
        assert!(h.query_by_label_contains("citadel").is_none());
        assert!(h.query_by_label_contains("one hour").is_none());
        assert!(h.query_by_label_contains("5,000,000").is_none());
        assert!(h.query_by_label(VERIFIED).is_none());
        // The deterministic rows are exactly what they were.
        assert_eq!(digest(&h), before);
        h.get_by_label("Skill finish · Gunnery V");
        h.get_by_label("28 Nov 12:08 UTC · in 8 min");
        h.get_by_label("Fit readiness · Rifter · fit 1");
        assert_eq!(count(&h, "Confirmed"), 5);
        harness::assert_structural(&h, View::Dashboard, size);

        // Generating again replaces the refusal with a checked answer.
        h.get_by_label("Generate briefing").click();
        h.run_steps(3);
        assert!(h.query_by_label("Briefing withheld").is_none());
        h.get_by_label(VERIFIED);
    }
}

/// The dashboard itself, without the shell, for a signed-in pilot
/// outside demo mode, on state that was never read from ESI.
fn live_panel(model: &str) -> Harness<'static, mimir::app::state::AppState> {
    use mimir::names::{sde::Sde, FittingTypes, NameResolver};
    use mimir::storage::repositories::CharacterRow;
    let sde = Sde::load_bundled().unwrap();
    let types = FittingTypes::shared_bundled().unwrap();
    let dogma = mimir::fitting::dogma_catalogue::shared_bundled_dogma().unwrap();
    let resolver = NameResolver::default();
    let mut cache = mimir::ui::portraits::PortraitImageCache::new();
    let mut state = mimir::app::state::AppState::new(false);
    state.characters = vec![CharacterRow {
        character_id: 910_000_001,
        name: "Nova Lyra".into(),
        ..Default::default()
    }];
    state.active_character_id = Some(910_000_001);
    state.combat_aar.ai_model = model.into();
    state.session.open();
    state.session_briefing.open = true;
    let mut h = Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(1280.0, 800.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, state| {
                mimir::ui::dashboard::show(
                    ui,
                    state,
                    &sde,
                    &resolver,
                    &mut cache,
                    Some((&types, &dogma)),
                )
            },
            state,
        );
    h.run_steps(3);
    h
}

#[test]
fn session_briefing_without_a_configured_model_still_shows_the_digest() {
    let mut h = live_panel("");
    assert!(h.query_by_label("Generate briefing").is_none());
    h.get_by_label("Session digest");
    h.get_by_label("Next 60 minutes");
    h.get_by_label("Computed on this device");
    // Nothing can be sent, so nothing is said about sending.
    assert!(h.query_by_label_contains("sent").is_none());
    // Evidence that was never checked is named, not assumed.
    h.get_by_label(
        "Nova Lyra · Skills Not checked · Assets Not checked · Industry jobs Not checked",
    );
    h.get_by_label("Evidence gap · Skills evidence");
    h.get_by_label("Evidence gap · Assets evidence");
    h.get_by_label("Evidence gap · Industry jobs evidence");
    assert_eq!(h.query_all_by_label("Unavailable").count(), 3);
    // Reminders are off for this pilot, and the panel says where to turn them on.
    h.get_by_label("Set up pilot reminders");
    h.get_by_label("120 min").click();
    h.run_steps(3);
    h.get_by_label("Next 120 minutes");
    h.get_by_label("Configure Local / Keychain AI").click();
    h.run_steps(3);
    let b = &h.state().session_briefing;
    assert!(
        b.configure_requested,
        "the shell opens Settings from this flag"
    );
    assert!(b.briefing.is_none() && !b.in_flight && b.generate_requested.is_none());
    assert!(b.digest.as_ref().is_some_and(|d| d.actions.len() == 3));
}

/// The panel says what has left this device, and only that. The
/// digest is always "computed on this device"; whether anything
/// was sent is a separate line that follows the request.
#[test]
fn session_briefing_says_what_was_sent_in_each_state_of_a_request() {
    use mimir::ai::session_briefing::{Bullet, ReasonCode};
    let mut h = live_panel("test-model");
    let nothing_sent = |h: &Harness<'static, mimir::app::state::AppState>| {
        h.query_all_by_label_contains("othing sent").count()
            + h.query_all_by_label_contains("Not sent").count()
    };
    // Before any request.
    h.get_by_label("Computed on this device");
    h.get_by_label("Nothing sent yet");
    h.get_by_label("Generate briefing").click();
    h.run_steps(2);
    let b = &h.state().session_briefing;
    assert_eq!(
        b.generate_requested, b.digest_sha256,
        "the click names its digest"
    );
    assert!(b.generate_requested.is_some());

    // Pending: the shell has spawned the request.
    let hash = h.state().session_briefing.digest_sha256.clone().unwrap();
    let b = &mut h.state_mut().session_briefing;
    b.generate_requested = None;
    b.in_flight = true;
    b.transmission = Transmission::Pending;
    h.run_steps(3);
    h.get_by_label("Sending this digest to your endpoint");
    h.get_by_label("Computed on this device");
    assert_eq!(
        nothing_sent(&h),
        0,
        "a send in progress is not 'nothing sent'"
    );

    // Success: a checked answer is on screen.
    let outcome = Ok(Briefing {
        focus: FocusCode::RecheckFirst,
        bullets: vec![Bullet {
            key: "A01".into(),
            reason: ReasonCode::EvidenceMissing,
        }],
        digest_sha256: hash,
        model_id: "test-model".into(),
    });
    let b = &mut h.state_mut().session_briefing;
    b.in_flight = false;
    b.transmission = Transmission::after(&outcome);
    b.briefing = outcome.ok();
    h.run_steps(3);
    h.get_by_label("Sent to your endpoint \u{00b7} answer verified");
    h.get_by_label(VERIFIED);
    h.get_by_label("Model test-model");
    h.get_by_label("Start by rechecking what cannot be confirmed yet.");
    h.get_by_label("The evidence is missing or out of date, so refresh it first.");
    assert_eq!(nothing_sent(&h), 0, "after a live send");

    // Rejection: the answer was sent for, and is withheld.
    let outcome: Result<Briefing, _> = Err(BriefingError::Rejected(vec![
        "Bullet 1 cites an action that is not in the digest.".into(),
    ]));
    let b = &mut h.state_mut().session_briefing;
    b.briefing = None;
    b.transmission = Transmission::after(&outcome);
    b.rejections = vec!["Bullet 1 cites an action that is not in the digest.".into()];
    h.run_steps(3);
    h.get_by_label("Sent to your endpoint \u{00b7} answer withheld");
    h.get_by_label("Briefing withheld");
    assert!(h.query_by_label(VERIFIED).is_none());
    assert_eq!(nothing_sent(&h), 0, "after a refused answer");

    // A request that got no usable answer was still attempted.
    let b = &mut h.state_mut().session_briefing;
    b.rejections.clear();
    b.transmission = Transmission::Failed;
    h.run_steps(3);
    h.get_by_label("Sending was attempted \u{00b7} no usable answer");
    assert_eq!(nothing_sent(&h), 0);

    // Refused on this device: this one did not leave.
    h.state_mut().session_briefing.transmission = Transmission::Refused;
    h.run_steps(3);
    h.get_by_label("Not sent \u{00b7} refused on this device");

    // Another window is another digest, and nothing of it was sent.
    h.get_by_label("120 min").click();
    h.run_steps(3);
    h.get_by_label("Nothing sent yet");
    h.get_by_label("Computed on this device");
}

/// Unticking the last pilot covers nobody. The active pilot is not
/// quietly put back, and Generate stays disabled.
#[test]
fn session_briefing_clearing_the_last_pilot_disables_generate_without_a_fallback() {
    for size in harness::VIEWPORTS {
        let mut h = deck(size);
        open_briefing(&mut h);
        let covered = |h: &Harness<'static, MimirApp>| -> Vec<String> {
            digest(h).pilots.iter().map(|p| p.pilot.clone()).collect()
        };
        // Before any choice, the active pilot is covered.
        assert_eq!(covered(&h), ["Aria Voss"]);
        assert!(!h.state().state.session_briefing.pilots_chosen);
        assert!(!h
            .get_by_label("Generate briefing")
            .accesskit_node()
            .is_disabled());

        h.get_by_role_and_label(egui::Role::CheckBox, "Aria Voss")
            .click();
        h.run_steps(3);
        let b = &h.state().state.session_briefing;
        assert!(b.pilots_chosen && b.pilots.is_empty());
        assert!(covered(&h).is_empty(), "the active pilot came back");
        assert!(digest(&h).actions.is_empty());
        h.get_by_label("No pilot is chosen. Tick at least one pilot to compile a briefing.");
        h.get_by_label("Choose a pilot first");
        assert!(h.query_by_label("Session digest").is_none());
        assert!(h.query_by_label_contains("Gunnery").is_none());
        assert!(h.query_by_label_contains("Rifter").is_none());

        // Generate is shown, disabled, and does nothing when tried.
        assert!(h
            .get_by_label("Generate briefing")
            .accesskit_node()
            .is_disabled());
        h.get_by_label("Generate briefing").click();
        h.run_steps(3);
        let b = &h.state().state.session_briefing;
        assert!(b.generate_requested.is_none() && b.briefing.is_none() && !b.in_flight);
        assert_eq!(b.transmission, Transmission::NotSent);
        assert!(h.query_by_label(VERIFIED).is_none());
        harness::assert_structural(&h, View::Dashboard, size);

        // Ticking another pilot covers that pilot and nobody else.
        h.get_by_role_and_label(egui::Role::CheckBox, "Marcus Hale")
            .click();
        h.run_steps(3);
        assert_eq!(covered(&h), ["Marcus Hale"]);
        assert!(digest(&h).actions.iter().all(|a| a.pilot == "Marcus Hale"));
        assert!(h.query_by_label_contains("Gunnery").is_none());
        // Ticking the first pilot again brings their actions back.
        h.get_by_role_and_label(egui::Role::CheckBox, "Aria Voss")
            .click();
        h.run_steps(3);
        assert_eq!(covered(&h).len(), 2);
        h.get_by_label("Skill finish \u{00b7} Gunnery V");
        assert!(!h
            .get_by_label("Generate briefing")
            .accesskit_node()
            .is_disabled());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn session_briefing_digest_narrative_and_refusal_snapshots() {
    if !harness::adapter_available_or_skip("Session briefing") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        for variant in ["offline_digest", "validated_briefing", "rejected_fallback"] {
            let mut h = deck(size);
            h.set_render_cursor(false);
            open_briefing(&mut h);
            h.get_by_label("120 min").click();
            h.run_steps(3);
            match variant {
                "validated_briefing" => {
                    h.get_by_label("Generate briefing").click();
                    h.run_steps(3);
                    h.get_by_label(VERIFIED);
                }
                "rejected_fallback" => {
                    refuse(&mut h);
                    h.get_by_label("Briefing withheld");
                }
                _ => {}
            }
            h.snapshot_options(
                format!("card_712/{variant}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
