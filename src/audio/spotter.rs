//! An earcon leads each burst. Speech becomes eligible when the window
//! closes, and can wait for the previous utterance for at most four seconds.
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use crate::combat_aar::parser_and_correlation::{parse_log_event, DamageDirection};
use crate::daemon::{LogEvent, LogEventKind, LogSource};
use crate::starmap::UniverseGraph;

use super::earcons::Cue;

const WINDOW: Duration = Duration::from_secs(5);
const MAX_AGE: Duration = Duration::from_secs(4);
pub(super) const CAPACITY: usize = 32;

#[derive(Debug)]
pub(super) struct Speech {
    pub text: String,
    queued: Instant,
}

impl Speech {
    pub fn fresh(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.queued) <= MAX_AGE
    }
}

#[derive(Debug)]
pub(super) enum Output {
    Earcon(Cue),
    Speech(Speech),
}

#[derive(Debug)]
struct Burst {
    due: Instant,
    count: u32,
    jumps: u8,
}

impl Burst {
    fn summary(&self) -> Speech {
        // Deliberately use a closed vocabulary. Never splice a system ID,
        // pilot, ship, or arbitrary chat content into either voice engine.
        const COUNTS: [&str; 13] = [
            "none", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
            "eleven", "twelve",
        ];
        let range = match self.jumps {
            0 => "in system",
            1 => "one jump",
            _ => "two jumps",
        };
        let text = if self.count == 1 {
            format!("Hostile reported, {range}")
        } else {
            let count = COUNTS.get(self.count as usize).unwrap_or(&"many");
            format!("Fleet spike, {count} reported, {range}")
        };
        Speech {
            text,
            queued: self.due,
        }
    }
}

#[derive(Default, Debug)]
pub(super) struct Queue {
    bursts: BTreeMap<i64, Burst>,
    last: HashMap<Cue, Instant>,
    ready: Vec<(Instant, Output)>,
}

impl Queue {
    fn close_windows(&mut self, now: Instant) {
        self.bursts.retain(|_, burst| {
            if burst.due > now {
                return true;
            }
            if self.ready.len() < CAPACITY && now.duration_since(burst.due) <= MAX_AGE {
                self.ready
                    .push((burst.due, Output::Speech(burst.summary())));
            }
            false
        });
    }

    pub(super) fn clear_system(&mut self, system: i64) {
        self.bursts.remove(&system);
    }

    pub(super) fn intel(&mut self, system: i64, jumps: u8, count: u32, now: Instant) {
        self.close_windows(now);
        let cue = match jumps {
            0 => Cue::HostileHere,
            1 => Cue::HostileAdjacent,
            2 => Cue::HostileNearby,
            _ => return,
        };
        if let Some(burst) = self.bursts.get_mut(&system) {
            burst.count = burst.count.saturating_add(count.max(1));
            burst.jumps = jumps;
        } else if self.bursts.len() < CAPACITY && self.ready.len() < CAPACITY {
            self.bursts.insert(
                system,
                Burst {
                    due: now + WINDOW,
                    count: count.max(1),
                    jumps,
                },
            );
            self.ready.push((now, Output::Earcon(cue)));
        }
    }

    pub(super) fn signal(&mut self, cue: Cue, now: Instant, cooldown: u32) {
        if self.ready.len() + 2 > CAPACITY
            || self.last.get(&cue).is_some_and(|last| {
                now.saturating_duration_since(*last) < Duration::from_secs(u64::from(cooldown))
            })
        {
            return;
        }
        let phrase = match cue {
            Cue::HoldFull => "Hold full",
            Cue::CriticalMass => "Wormhole mass critical",
            Cue::DamageSpike => "Incoming damage spike",
            _ => return,
        };
        self.last.insert(cue, now);
        self.ready.push((now, Output::Earcon(cue)));
        self.ready.push((
            now,
            Output::Speech(Speech {
                text: phrase.into(),
                queued: now,
            }),
        ));
    }

    pub(super) fn drain(&mut self, now: Instant) -> Vec<Output> {
        self.close_windows(now);
        std::mem::take(&mut self.ready)
            .into_iter()
            .filter_map(|(at, event)| {
                let valid = match &event {
                    Output::Earcon(_) => now.saturating_duration_since(at) <= MAX_AGE,
                    Output::Speech(line) => {
                        line.fresh(now) && (1..=6).contains(&line.text.split_whitespace().count())
                    }
                };
                valid.then_some(event)
            })
            .collect()
    }

    #[cfg(test)]
    pub(super) fn has_pending(&self) -> bool {
        !self.ready.is_empty() || !self.bursts.is_empty()
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.bursts.values().map(|burst| burst.due).min()
    }
}

/// The chain notebook's maximum single-jump mass does not describe remaining
/// mass. Only the client reporting a critical state can trigger this cue.
pub(super) fn game_cue(event: &LogEvent) -> Option<Cue> {
    if event.source != LogSource::GameLog {
        return None;
    }
    match event.kind {
        LogEventKind::Combat => {
            let damage = parse_log_event(event)?;
            // A single incoming hit of at least 1,000 HP. Damage is in tenths.
            (damage.direction == DamageDirection::Incoming && damage.amount_tenths >= 10_000)
                .then_some(Cue::DamageSpike)
        }
        LogEventKind::Notify | LogEventKind::Mining => {
            let body = event.body.trim().trim_end_matches('.');
            if crate::hud::model::hold_full_notice(body) {
                Some(Cue::HoldFull)
            } else if [
                "Wormhole mass critical",
                "Wormhole mass is critical",
                "This wormhole has had its stability critically disrupted by the mass of numerous ships passing through and is on the verge of collapse",
            ].iter().any(|text| body.eq_ignore_ascii_case(text)) {
                Some(Cue::CriticalMass)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Only the origin and its first two rings of gate neighbors are relevant.
pub(super) fn distance(graph: &UniverseGraph, origin: u32, system: i64) -> Option<u8> {
    let target = graph.index_of(system)?;
    if target == origin {
        return Some(0);
    }
    let adjacent = graph.gate_neighbors(origin);
    if adjacent.contains(&target) {
        return Some(1);
    }
    adjacent
        .iter()
        .any(|&index| graph.gate_neighbors(index).contains(&target))
        .then_some(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{AudioBackend, AudioSpotter};

    #[test]
    fn audio_spotter_six_reports_make_one_adjacent_signal_and_summary() {
        let mut queue = Queue::default();
        let start = Instant::now();
        let mut events = Vec::new();
        for n in 0..6 {
            let now = start + Duration::from_millis(n * 500);
            queue.intel(30_000_142, 1, 1, now);
            events.extend(queue.drain(now));
            assert!(matches!(
                events.as_slice(),
                [Output::Earcon(Cue::HostileAdjacent)]
            ));
        }
        assert!(queue.drain(start + Duration::from_millis(4999)).is_empty());
        events = queue.drain(start + Duration::from_secs(5));
        let [Output::Speech(line)] = events.as_slice() else {
            panic!("expected one phrase")
        };
        assert_eq!(line.text, "Fleet spike, six reported, one jump");
        assert!(line.text.split_whitespace().count() <= 6);
        assert!(queue.drain(start + Duration::from_secs(6)).is_empty());
    }

    #[test]
    fn audio_spotter_stale_speech_and_panic_mute_clear_the_queue() {
        let start = Instant::now();
        let mut audio = AudioSpotter::default();
        audio.settings.enabled = true;
        audio.queue.signal(Cue::DamageSpike, start, 5);
        assert!(audio
            .queue
            .drain(start + Duration::from_millis(4001))
            .is_empty());
        audio.queue.intel(1, 0, 1, start);
        audio.queue.signal(Cue::CriticalMass, start, 5);
        audio.panic_mute();
        audio.panic_mute();
        assert!(audio.settings.muted);
        assert!(audio.queue.drain(start + Duration::from_secs(5)).is_empty());
        assert!(matches!(audio.backend, AudioBackend::NoOp));
    }

    #[test]
    fn audio_spotter_windows_are_per_system_and_ignore_cleared_or_distant_reports() {
        let mut queue = Queue::default();
        let start = Instant::now();
        for (system, jumps) in [(1, 0), (2, 2), (3, 1), (4, 3)] {
            queue.intel(system, jumps, 1, start);
        }
        assert_eq!(queue.drain(start).len(), 3);
        queue.clear_system(3);
        queue.intel(2, 2, 7, start + Duration::from_secs(4));
        let at = start + WINDOW;
        queue.intel(2, 2, 1, at);
        let events = queue.drain(at);
        let [Output::Speech(here), Output::Speech(near), Output::Earcon(Cue::HostileNearby)] =
            events.as_slice()
        else {
            panic!("independent windows")
        };
        assert_eq!(here.text, "Hostile reported, in system");
        assert_eq!(near.text, "Fleet spike, eight reported, two jumps");
        assert!(near.fresh(at + MAX_AGE));
        assert!(!near.fresh(at + MAX_AGE + Duration::from_millis(1)));
        assert!(queue.drain(at + WINDOW + Duration::from_secs(5)).is_empty());
    }

    #[test]
    fn audio_spotter_cooldowns_are_per_rule_and_speech_has_no_raw_identifiers() {
        let mut queue = Queue::default();
        let start = Instant::now();
        for cue in [Cue::CriticalMass, Cue::HoldFull, Cue::DamageSpike] {
            queue.signal(cue, start, 10);
            queue.signal(cue, start + Duration::from_secs(1), 10);
        }
        queue.intel(30_000_142, 0, u32::MAX, start);
        let mut events = queue.drain(start + Duration::from_secs(1));
        assert_eq!(events.len(), 7);
        events.extend(queue.drain(start + WINDOW));
        assert_eq!(events.len(), 8);
        for event in events {
            if let Output::Speech(line) = event {
                assert!(!line.text.contains(|c: char| c.is_ascii_digit()));
                assert!((1..=6).contains(&line.text.split_whitespace().count()));
            }
        }
        let next = start + Duration::from_secs(10);
        queue.signal(Cue::HoldFull, next, 10);
        assert_eq!(queue.drain(next).len(), 2);
    }
}
