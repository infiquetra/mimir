//! A location poll can skip several systems. Correlate consecutive, in-space
//! fixes with the active listener's local session messages. Even a matching
//! jump says nothing about the kind, lifetime or permissions of a connection.

use super::{LogEvent, LogEventKind, LogSource};
use crate::starmap::intel_fusion::parse_log_timestamp;

// Allow some scheduling jitter around one 60-second location poll, never
// bridge two full polls. Hold at most one bounded arrival from each source.
const MAX_INTERVAL_SECS: i64 = 90;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum JumpVerdict {
    #[default]
    Unconfirmed,
    Direct,
    Blocked,
}

#[derive(Clone, Default)]
pub struct JumpGuard {
    window: Option<Window>,
}

impl std::fmt::Debug for JumpGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JumpGuard")
            .field("tracking", &self.window.is_some())
            .finish()
    }
}

#[derive(Clone)]
struct Window {
    pilot: String,
    origin: String,
    opened: i64,
    game: Option<Arrival>,
    local: Option<Arrival>,
    blocked: bool,
}

#[derive(Clone)]
struct Arrival {
    destination: String,
    at: i64,
}

fn valid_name(name: &str) -> bool {
    name.len() <= 64
        && name.trim() == name
        && name.chars().any(char::is_alphabetic)
        && !name.chars().any(char::is_control)
        && !name.starts_with("Unknown ")
}

impl JumpGuard {
    /// Pass a resolved system for an in-space fix, or None to break continuity
    /// on docking, location error or missing resolution. Never reuse evidence.
    pub fn fix(&mut self, pilot: &str, system: Option<&str>, at_unix: i64) -> JumpVerdict {
        let previous = self.window.take();
        let Some(system) = system.filter(|s| valid_name(s) && valid_name(pilot)) else {
            return JumpVerdict::Blocked;
        };
        let verdict = match previous.filter(|w| w.pilot == pilot) {
            Some(w) if at_unix <= w.opened => return JumpVerdict::Blocked,
            Some(w) => w.check(system, at_unix),
            None => JumpVerdict::Unconfirmed,
        };
        self.window = Some(Window {
            pilot: pilot.to_owned(),
            origin: system.to_owned(),
            opened: at_unix,
            game: None,
            local: None,
            blocked: false,
        });
        tracing::debug!("[EXPLORE] local jump correlation verdict={verdict:?}");
        verdict
    }

    /// Call before the bounded recent-event ring can evict any intervening
    /// jump or death. No raw message text is retained.
    pub fn observe(&mut self, event: &LogEvent) {
        let Some(window) = &mut self.window else {
            return;
        };
        if !window.blocked && event.listener.as_deref() == Some(window.pilot.as_str()) {
            window.blocked = !window.accept(event);
        }
    }
}

impl Window {
    fn check(&self, system: &str, at: i64) -> JumpVerdict {
        if self.blocked || at.saturating_sub(self.opened) > MAX_INTERVAL_SECS {
            return JumpVerdict::Blocked;
        }
        let Some(game) = &self.game else {
            return JumpVerdict::Unconfirmed;
        };
        if game.at > at
            || self.origin == system
            || game.destination != system
            || self.local.as_ref().is_some_and(|local| {
                local.destination != system || local.at < game.at || local.at > at
            })
        {
            return JumpVerdict::Blocked;
        }
        JumpVerdict::Direct
    }

    // Game and chat files can be drained in either order. Validate chronology
    // from their UTC timestamps when closing the window.
    fn accept(&mut self, event: &LogEvent) -> bool {
        let body = event.body.trim();
        let (slot, destination) = match event.source {
            LogSource::GameLog => {
                let jump = body
                    .strip_prefix("Jumping from ")
                    .and_then(|s| s.split_once(" to "));
                let Some((origin, destination)) = jump else {
                    // An unfamiliar notification could be a session change,
                    // a localized death message or a failed jump. Allow only
                    // known unrelated activity inside a corroborated interval.
                    return event.kind == LogEventKind::Mining
                        || (event.kind == LogEventKind::Notify
                            && matches!(body, "Warp drive active" | "Warp drive active."));
                };
                if event.kind != LogEventKind::Notify || origin != self.origin {
                    return false;
                }
                (
                    &mut self.game,
                    destination.strip_suffix('.').unwrap_or(destination),
                )
            }
            LogSource::ChatLog => {
                if event.kind != LogEventKind::Chat
                    || event.channel.as_deref() != Some("Local")
                    || event.speaker.as_deref() != Some("EVE System")
                {
                    return true;
                }
                let Some((channel, destination)) = body.split_once(':') else {
                    return false;
                };
                if channel.trim_end() != "Channel changed to Local" {
                    return false;
                }
                (&mut self.local, destination.trim())
            }
        };
        let Some(at) = event.timestamp.as_deref().and_then(parse_log_timestamp) else {
            return false;
        };
        if slot.is_some() || at <= self.opened || !valid_name(destination) {
            return false;
        }
        *slot = Some(Arrival {
            destination: destination.to_owned(),
            at,
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::{parse_gamelog_line, FileState, LogTailer};
    use super::*;

    const PILOT: &str = "Test Pilot";
    const DIRECT: &str = "Jumping from Aria to Boreas.";

    fn start() -> i64 {
        parse_log_timestamp("2026.11.28 10:00:00").unwrap()
    }

    fn opened() -> JumpGuard {
        let mut guard = JumpGuard::default();
        assert_eq!(
            guard.fix(PILOT, Some("Aria"), start()),
            JumpVerdict::Unconfirmed
        );
        guard
    }

    fn game(body: &str) -> LogEvent {
        parse_gamelog_line(
            &format!("[ 2026.11.28 10:00:10 ] (notify) {body}"),
            Some(PILOT),
        )
        .unwrap()
    }

    fn local(destination: &str) -> LogEvent {
        let fixture = format!(
            "Channel Name: Local\nListener: {PILOT}\n[ 2026.11.28 10:00:11 ] EVE System > Channel changed to Local : {destination}\n"
        );
        let bytes: Vec<_> = fixture.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let (mut events, _) = LogTailer::ingest_chat(&mut FileState::default(), &bytes, true);
        events.pop().unwrap()
    }

    fn close(guard: &mut JumpGuard) -> JumpVerdict {
        guard.fix(PILOT, Some("Boreas"), start() + 60)
    }

    #[test]
    fn shared_chain_overlay_exact_game_jump_can_agree_with_local_in_either_delivery_order() {
        let mut other = game("Your capsule has been destroyed.");
        other.listener = Some("Second Pilot".into());
        let mut player_chat = local("Cygnus");
        player_chat.speaker = Some("Second Pilot".into());
        for events in [
            vec![game(DIRECT)],
            vec![other, player_chat, game("Warp drive active"), game(DIRECT)],
            vec![game(DIRECT), local("Boreas")],
            vec![local("Boreas"), game(DIRECT)],
        ] {
            let mut guard = opened();
            for event in events {
                guard.observe(&event);
            }
            let debug = format!("{guard:?}");
            for private in [PILOT, "Aria", "Boreas"] {
                assert!(!debug.contains(private));
            }
            assert_eq!(close(&mut guard), JumpVerdict::Direct);
            assert_eq!(
                guard.fix(PILOT, Some("Aria"), start() + 120),
                JumpVerdict::Unconfirmed
            );
        }
    }

    #[test]
    fn shared_chain_overlay_polls_chat_and_another_listener_cannot_establish_a_jump() {
        let mut guard = opened();
        assert_eq!(close(&mut guard), JumpVerdict::Unconfirmed);
        for listener in [None, Some("Second Pilot".to_string())] {
            let mut guard = opened();
            let mut other = game(DIRECT);
            other.listener = listener;
            guard.observe(&other);
            guard.observe(&local("Boreas"));
            assert_eq!(close(&mut guard), JumpVerdict::Unconfirmed);
        }
        let mut guard = opened();
        guard.observe(&game(DIRECT));
        assert_eq!(
            guard.fix("Second Pilot", Some("Boreas"), start() + 60),
            JumpVerdict::Unconfirmed
        );
    }

    #[test]
    fn shared_chain_overlay_rejects_multiple_jumps_pod_express_and_ambiguous_changes() {
        for events in [
            vec![
                game("Jumping from Aria to Cygnus."),
                game("Jumping from Cygnus to Boreas."),
            ],
            vec![game(DIRECT), game(DIRECT)],
            vec![game(DIRECT), game("Your capsule has been destroyed.")],
            vec![game("Clone activated"), game(DIRECT)],
            vec![game("Unrecognized notification"), game(DIRECT)],
            vec![game("Docking request accepted"), game(DIRECT)],
            vec![game(DIRECT), game("Session change in progress")],
            vec![game(DIRECT), game("Jumping through a wormhole")],
            vec![game(DIRECT), local("Cygnus")],
            vec![game(DIRECT), local("Cygnus"), local("Boreas")],
            vec![game("Jumping from Cygnus to Boreas.")],
            vec![game("Jumping from Aria to Cygnus.")],
        ] {
            let mut guard = opened();
            for event in events {
                guard.observe(&event);
            }
            assert_eq!(close(&mut guard), JumpVerdict::Blocked);
        }
    }

    #[test]
    fn shared_chain_overlay_stale_or_unordered_evidence_and_docking_break_continuity() {
        for timestamp in [
            None,
            Some("bad timestamp"),
            Some("2026.11.28 09:59:59"),
            Some("2026.11.28 10:00:00"),
            Some("2026.11.28 10:01:01"),
        ] {
            let mut guard = opened();
            let mut event = game(DIRECT);
            event.timestamp = timestamp.map(str::to_owned);
            guard.observe(&event);
            assert_eq!(close(&mut guard), JumpVerdict::Blocked);
        }
        for elapsed in [-1, 0, MAX_INTERVAL_SECS + 1] {
            let mut guard = opened();
            guard.observe(&game(DIRECT));
            assert_eq!(
                guard.fix(PILOT, Some("Boreas"), start() + elapsed),
                JumpVerdict::Blocked
            );
        }
        let mut guard = opened();
        guard.observe(&game(DIRECT));
        assert_eq!(guard.fix(PILOT, None, start() + 20), JumpVerdict::Blocked);
        assert_eq!(close(&mut guard), JumpVerdict::Unconfirmed);
    }
}
