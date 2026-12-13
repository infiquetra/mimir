use super::*;
use crate::app::state::AppState;
use crate::daemon::{fsevents_logs::parse_gamelog_line, LogEventKind, LogSource};
use crate::storage::repositories::CharacterRow;
use earcons::Cue;

fn pilot() -> AppState {
    let mut state = AppState::new(false);
    for (character_id, name) in [(1, "First Pilot"), (2, "Second Pilot")] {
        state.characters.push(CharacterRow {
            character_id,
            name: name.into(),
            ..Default::default()
        });
    }
    state.set_active_character(1);
    state.audio.settings.enabled = true;
    state
}

fn game(body: &str) -> LogEvent {
    let stamp = chrono::Utc::now().format("%Y.%m.%d %H:%M:%S");
    parse_gamelog_line(&format!("[ {stamp} ] {body}"), Some("First Pilot")).unwrap()
}

#[test]
fn audio_spotter_gains_are_independent_clamped_linear_and_finite() {
    let mut settings = AudioSettings {
        master: 0.5,
        earcon: 2.0,
        voice: -1.0,
        cooldown_secs: 0,
        ..Default::default()
    };
    settings.normalize();
    assert_eq!(
        (settings.master, settings.earcon, settings.voice),
        (0.5, 1.0, 0.0)
    );
    assert_eq!(settings.cooldown_secs, 1);
    let mut queue = Queue::default();
    let now = Instant::now();
    queue.signal(Cue::HoldFull, now, 5);
    let pair = queue.drain(now);
    assert_eq!(settings.gain(&pair[0]), 0.5);
    assert_eq!(settings.gain(&pair[1]), 0.0);
    settings.voice = 0.4;
    assert_eq!(settings.gain(&pair[1]), 0.2);
    settings.earcon = f32::NAN;
    settings.master = 1.1;
    settings.normalize();
    assert_eq!((settings.master, settings.earcon), (1.0, 0.0));
}

#[test]
fn audio_spotter_invalid_storage_cannot_enable_remote_speech() {
    for raw in [
        r#"{"enabled":true,"voice_forge":true,"endpoint":"http://example.org:9876"}"#,
        r#"{"voice_forge":true,"voice_id":"../voice"}"#,
        "bad json",
    ] {
        let settings = AudioSettings::restore(Some(raw));
        assert!(!settings.voice_forge);
        assert!(tts::valid_endpoint(&settings.endpoint));
        assert!(tts::valid_voice(&settings.voice_id));
    }
}

#[test]
fn audio_spotter_no_output_under_tests_and_no_demo_request() {
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let mut audio = AudioSpotter::default();
    audio.settings.enabled = true;
    audio.settings.voice_forge = true;
    audio.settings.endpoint = format!("http://{}", socket.local_addr().unwrap());
    for demo in [true, false] {
        audio.game_event(&game("(notify) Your ore hold is full."), Instant::now());
        assert!(audio.pending());
        assert_eq!(audio.tick(demo, Instant::now()), None);
        assert!(matches!(audio.backend, AudioBackend::NoOp));
        assert!(!audio.pending());
        assert!(!audio.unavailable);
        assert_eq!(
            socket.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    assert!(AudioBackend::start().is_none());
}

#[test]
fn audio_spotter_missing_device_stays_silent_until_reenabled() {
    let mut audio = AudioSpotter::default();
    audio.settings.enabled = true;
    audio.queue.intel(1, 2, 3, Instant::now());
    let mut attempts = 0;
    for _ in 0..3 {
        audio.ensure_output(|| {
            attempts += 1;
            None
        });
    }
    assert_eq!(attempts, 1, "no repeating initialization or warnings");
    assert!(audio.unavailable);
    assert!(matches!(audio.backend, AudioBackend::NoOp));
    assert!(!audio.pending());
    audio.settings.enabled = false;
    audio.tick(false, Instant::now());
    assert!(!audio.unavailable);
}

#[test]
fn audio_spotter_only_active_fresh_game_receipts_trigger_audio() {
    let mut state = pilot();
    let hit = game("(combat) 1234 from Raven - Missile - Hits");
    let mut stale = hit.clone();
    stale.timestamp = Some("2000.01.01 11:00:00".into());
    let mut other = hit.clone();
    other.listener = Some("Second Pilot".into());
    let mut chat = hit.clone();
    chat.source = LogSource::ChatLog;
    for event in [
        stale,
        other,
        chat,
        game("(combat) 1000 to Raven - Missile - Hits"),
        game("(combat) 999 from Raven - Missile - Hits"),
        game("(mining) You mined ore"),
        game("(notify) Wormhole mass limit unknown"),
    ] {
        state.push_log_event(event);
        assert!(!state.audio.pending());
    }
    for (event, expected) in [
        (hit, Cue::DamageSpike),
        (game("(notify) Your mining hold is full."), Cue::HoldFull),
        (
            game("(notify) Wormhole mass is critical."),
            Cue::CriticalMass,
        ),
    ] {
        state.push_log_event(event);
        let signals = state.audio.queue.drain(Instant::now());
        assert!(
            matches!(signals.as_slice(), [Output::Earcon(cue), Output::Speech(_)] if *cue == expected)
        );
    }
}

#[test]
fn audio_spotter_pilot_switch_removal_and_demo_reset_every_queue() {
    let mut state = pilot();
    state.audio.settings.voice = 0.2;
    let receipt = game("(notify) Your cargo hold is full");
    state.push_log_event(receipt.clone());
    assert!(state.audio.pending());
    state.set_active_character(1);
    assert!(state.audio.pending());
    state.set_active_character(2);
    assert!(!state.audio.pending());
    state.push_log_event(receipt.clone());
    assert!(!state.audio.pending());
    state.audio.queue.intel(1, 1, 6, Instant::now());
    state.remove_character(2);
    assert!(!state.audio.pending());
    assert_eq!(state.audio.settings.voice, 0.2);
    state.push_log_event(receipt);
    assert!(state.audio.pending());
    state.demo = true;
    state.reset_for_mode_switch();
    assert!(!state.audio.pending());
    state.audio.queue.intel(2, 1, 1, Instant::now());
    state.clear_for_demo_exit();
    assert!(!state.audio.pending());
    assert!(!state.audio.settings.enabled);
}

#[test]
fn audio_spotter_proximity_uses_the_latest_jump_and_real_gate_neighbors() {
    let mut state = pilot();
    state.push_log_event(game("(notify) Jumping from Perimeter to Jita."));
    let graph = state.gate_graph().unwrap();
    let here = crate::hud::model::pilot_origin(&state, &graph).unwrap();
    assert_eq!(spotter::distance(&graph, here, 30_000_142), Some(0));
    assert_eq!(spotter::distance(&graph, here, 30_000_144), Some(1));
    let two = graph
        .gate_neighbors(here)
        .iter()
        .flat_map(|&next| graph.gate_neighbors(next))
        .find(|&&n| n != here && !graph.gate_neighbors(here).contains(&n))
        .unwrap();
    assert_eq!(
        spotter::distance(&graph, here, graph.node(*two).unwrap().system_id),
        Some(2)
    );
    let mut jump = game("(notify) Jumping from Jita to Perimeter.");
    jump.kind = LogEventKind::Notify;
    state.push_log_event(jump);
    let next = crate::hud::model::pilot_origin(&state, &graph).unwrap();
    assert_ne!(here, next);
    assert_eq!(spotter::distance(&graph, next, 30_000_142), Some(1));
}
