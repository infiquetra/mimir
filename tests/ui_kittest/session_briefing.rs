//! Session briefing on the Command Deck (#712), through the real
//! shell on bundled demo data. Nothing here reaches a model: demo
//! mode answers in memory, and the refused state is produced by the
//! same local validator a live answer passes through.
use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::ai::session_briefing::{parse_briefing_response, validate, SessionDigest};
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

/// A model answer that invents one action and misstates another.
fn refuse(h: &mut Harness<'static, MimirApp>) -> Vec<String> {
    let digest = digest(h);
    let first = &digest.actions[0];
    let answer = serde_json::json!({
        "summary": "Refuel the citadel first.",
        "bullets": [
            {"action_key": "A99", "rationale": "Invented.", "due_utc": null,
             "minutes": null, "isk": null, "shortage_units": null},
            {"action_key": first.key, "rationale": "Misdated.",
             "due_utc": "2026-11-28T23:59:00Z", "minutes": null,
             "isk": 5_000_000, "shortage_units": null},
        ],
    })
    .to_string();
    let reasons = validate(
        &parse_briefing_response(&answer).unwrap(),
        &digest,
        "test-model",
    )
    .expect_err("the validator refuses an invented action");
    h.state_mut().state.session_briefing.rejections = reasons.clone();
    h.run_steps(3);
    reasons
}

fn count(h: &Harness<'static, MimirApp>, label: &str) -> usize {
    h.query_all_by_label(label).count()
}

const DEMO_SUMMARY: &str = "Demo briefing: the first actions of the digest, in digest order \
                            (offline, no model contacted).";
const QUEUE_RATIONALE: &str = "An empty queue trains nothing, so refill it first.";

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
        h.get_by_label("Computed on this device · nothing sent");
        h.get_by_label("Aria Voss · Skills Demo data · Assets Demo data · Industry jobs Demo data");
        h.get_by_label("Skill finish · Gunnery V");
        h.get_by_label("28 Nov 12:08 UTC · in 8 min");
        h.get_by_label("Skill finish · Small Hybrid Turret IV");
        h.get_by_label("28 Nov 12:45 UTC · in 45 min");
        h.get_by_label("Fit readiness · Demo Brawler");
        h.get_by_label("214 units short");
        h.get_by_label("Fit readiness · Mission Runner");
        h.get_by_label("15 units short");
        h.get_by_label("Optional · the digest above stands on its own");
        assert_eq!(digest(&h).actions.len(), 4);
        assert_eq!(count(&h, "Confirmed"), 4);

        // Twenty minutes: only the first level is inside the window.
        h.get_by_label("20 min").click();
        h.run_steps(3);
        h.get_by_label("Next 20 minutes");
        h.get_by_label("Skill finish · Gunnery V");
        assert!(h
            .query_by_label("Skill finish · Small Hybrid Turret IV")
            .is_none());
        h.get_by_label("Fit readiness · Demo Brawler");
        assert_eq!(digest(&h).actions.len(), 3);

        // Two hours: the third level and the end of the queue join.
        h.get_by_label("120 min").click();
        h.run_steps(3);
        h.get_by_label("Next 120 minutes");
        h.get_by_label("Skill finish · Small Hybrid Turret IV");
        h.get_by_label("Queue ends");
        assert_eq!(count(&h, "28 Nov 13:40 UTC · in 100 min"), 2);
        assert_eq!(digest(&h).actions.len(), 6);
        let keys: Vec<String> = digest(&h).actions.iter().map(|a| a.key.clone()).collect();
        assert_eq!(keys, ["A01", "A02", "A03", "A04", "A05", "A06"]);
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
        assert!(!b.in_flight && !b.generate_requested);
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
        assert!(h
            .query_by_label("Figures verified against the digest")
            .is_none());
        // The call to action works from the keyboard.
        h.get_by_label("Generate briefing").focus();
        h.step();
        h.key_press(egui::Key::Enter);
        h.run_steps(3);
        h.get_by_label("Figures verified against the digest");
        h.get_by_label("Model demo-offline");
        h.get_by_label(DEMO_SUMMARY);
        // Three ranked bullets: two skill clocks and one stock line.
        assert_eq!(count(&h, QUEUE_RATIONALE), 2);
        h.get_by_label("Stock on hand decides what can undock tonight.");
        // Each bullet repeats its digest row, figures included.
        assert_eq!(count(&h, "Skill finish · Gunnery V"), 2);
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
        assert!(h
            .query_by_label("Figures verified against the digest")
            .is_none());
        assert!(h.query_by_label(DEMO_SUMMARY).is_none());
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
                "Bullet 1 cites an action that is not in the digest.",
                "A01 (Skill finish · Gunnery V): the time does not match the digest.",
                "A01 (Skill finish · Gunnery V): the ISK figure does not match the digest.",
            ]
        );
        h.get_by_label("Briefing withheld");
        h.get_by_label("3 claims failed the digest check. The actions above are unchanged.");
        for reason in &reasons {
            h.get_by_label(reason.as_str());
        }
        // Nothing of the refused answer is shown.
        assert!(h.query_by_label_contains("citadel").is_none());
        assert!(h.query_by_label_contains("5,000,000").is_none());
        assert!(h
            .query_by_label("Figures verified against the digest")
            .is_none());
        // The deterministic rows are exactly what they were.
        assert_eq!(digest(&h), before);
        h.get_by_label("Skill finish · Gunnery V");
        h.get_by_label("28 Nov 12:08 UTC · in 8 min");
        h.get_by_label("Fit readiness · Demo Brawler");
        assert_eq!(count(&h, "Confirmed"), 4);
        harness::assert_structural(&h, View::Dashboard, size);

        // Generating again replaces the refusal with a checked answer.
        h.get_by_label("Generate briefing").click();
        h.run_steps(3);
        assert!(h.query_by_label("Briefing withheld").is_none());
        h.get_by_label("Figures verified against the digest");
    }
}

/// A signed-in pilot outside demo mode with no model configured:
/// the dashboard itself, without the shell, on state that was never
/// read from ESI.
#[test]
fn session_briefing_without_a_configured_model_still_shows_the_digest() {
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
    state.combat_aar.ai_model.clear();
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
    assert!(h.query_by_label("Generate briefing").is_none());
    h.get_by_label("Session digest");
    h.get_by_label("Next 60 minutes");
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
    assert!(b.briefing.is_none() && !b.in_flight && !b.generate_requested);
    assert!(b.digest.as_ref().is_some_and(|d| d.actions.len() == 3));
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
                    h.get_by_label("Figures verified against the digest");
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
