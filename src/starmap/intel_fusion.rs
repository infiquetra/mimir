//! Live intel fusion (#647): parse local intel-chat
//! lines from the daemon (`src/daemon/`, card #655) into
//! derived per-system threat records, decay them over
//! 5m/15m/30m windows, and enrich them with rate-limited
//! public ESI system-kills lookups.
//!
//! Privacy contract (issue gate): chat text is parsed in
//! memory only. [`IntelState`] stores derived records
//! only (resolved system and hull names, counts, flags,
//! timestamps, channel names) — never the raw line and
//! never the speaker, so no pilot name and no chat prose
//! can reach the feed, a log line, or the network. The
//! kills lookup sends no chat content at all: it fetches
//! the public universe-wide ESI kill list. Every tracing
//! line here uses the `[INTEL]` tag and carries counts
//! and resolved system names only.

use std::collections::{HashMap, HashSet};

use crate::config::EveConfig;
use crate::daemon::{LogEvent, LogEventKind, LogSource};
use crate::names::fitting_types::FittingTypes;

use super::graph::UniverseGraph;

/// Exponential decay half-life in seconds (7.5 minutes):
/// a report keeps ~63% of its severity at 5m, 25% at
/// 15m, and ~6% at 30m, then contributes exactly zero.
pub const THREAT_HALF_LIFE_SECS: f64 = 450.0;
/// Hard cutoff: reports older than 30 minutes never
/// contribute to a threat score.
pub const THREAT_WINDOW_SECS: i64 = 30 * 60;
/// Minimum spacing between public kills lookups (issue
/// rate-limit contract: >= 60 s, `User-Agent:
/// Alidade/<version>` from [`EveConfig`]).
pub const KILLS_MIN_INTERVAL_SECS: i64 = 60;
/// Session cap on derived intel records (oldest dropped).
pub const INTEL_REPORT_CAP: usize = 200;
/// A public kills snapshot only enters kills state at
/// this many ship kills in the last hour (tracked
/// systems have a lower floor,
/// [`KILLS_TRACKED_MIN_SHIP_KILLS`]), so enrichment
/// corroborates intel instead of flooding the feed with
/// every system that lost a shuttle. Zero-ship-kill
/// ratting rows are never admitted (#647 repair).
pub const KILLS_FEED_THRESHOLD: i64 = 10;
/// Minimum ship kills for a system already tracked from
/// chat to enter kills state.
pub const KILLS_TRACKED_MIN_SHIP_KILLS: i64 = 3;
/// Hard timeout on the public kills request (#647
/// repair): a hung endpoint must never wedge the
/// single-flight flag for the session.
pub const KILLS_REQUEST_TIMEOUT_SECS: u64 = 15;

/// System-name mentions in this class only count as
/// intel when capitalized AND carrying gate/ship/
/// hostile context, so ordinary conversation never
/// raises a false gatecamp pulse. A single-token name
/// is in the class when ANY of these hold (#647
/// repair): it is four letters or fewer (Exit, Pain,
/// Half, Van — every short English trap in the bundled
/// universe), it is a common English word
/// ([`ENGLISH_WORD_SYSTEMS`], derived from the bundled
/// universe and test-pinned against it), it also names
/// a bundled hull (derived at parser construction), or
/// it is a known trivia trap ([`TRAP_SYSTEM_WORDS`]).
/// Hull-colliding names additionally never resolve as
/// the system on the same token span as the hull
/// ("Naga on gate" is a ship report, not system Naga).
const ENGLISH_WORD_SYSTEMS: &[&str] = &[
    "abstention",
    "access",
    "adroit",
    "arena",
    "celerity",
    "chivalric",
    "couth",
    "decorum",
    "equity",
    "erudite",
    "fortitude",
    "gallant",
    "gateway",
    "lustre",
    "manifest",
    "mettle",
    "parts",
    "perimeter",
    "prism",
    "ratiocinate",
    "reset",
    "repute",
    "rigor",
    "sagacity",
    "slays",
    "solemn",
    "steadfast",
    "tenacity",
    "triumph",
    "utopia",
    "valiance",
    "venerate",
];

/// Non-English trivia traps: real systems whose names
/// appear in ordinary sentences often enough to need
/// the same guard (Poitot). `scaling` was listed here
/// until the #647 repair — no such system exists in
/// the bundled universe; the integrity test now fails
/// on any entry that names no real system.
const TRAP_SYSTEM_WORDS: &[&str] = &["poitot"];

/// Interdictor hulls whose mere mention implies a bubble
/// camp even without the word "dictor".
const DICTOR_HULLS: &[&str] = &["sabre", "flycatcher", "eris", "heretic"];

/// Where one derived intel record came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntelSource {
    Chat,
    SystemKills,
}

/// One derived intel record. Deliberately has no raw
/// line and no speaker field: the parser drops both the
/// moment extraction finishes (privacy gate).
#[derive(Debug, Clone, PartialEq)]
pub struct IntelReport {
    pub system_id: i64,
    pub system_name: String,
    /// Adjacent system named as the camped gate's far
    /// side ("Hykkota gate"), when the line names one.
    pub gate_system_name: Option<String>,
    pub ships: Vec<String>,
    pub hostile_count: Option<u32>,
    pub clear: bool,
    pub gatecamp: bool,
    pub smartbomb: bool,
    pub dictor: bool,
    pub source: IntelSource,
    /// Intel channel the line arrived on (chat only);
    /// backs the view's channel filters.
    pub channel: Option<String>,
    pub at_unix: i64,
}

impl IntelReport {
    /// Short badge labels for the feed, most severe first.
    pub fn badges(&self) -> Vec<&'static str> {
        let mut badges = Vec::new();
        if self.clear {
            badges.push("Clear");
        }
        if self.smartbomb {
            badges.push("Smartbomb");
        }
        if self.gatecamp {
            badges.push("Gatecamp");
        }
        if self.dictor {
            badges.push("Dictor");
        }
        if self.source == IntelSource::SystemKills {
            badges.push("Kills spike");
        }
        badges
    }

    /// Undayed severity in `0.0..=1.0`. Clear reports
    /// carry no severity (they reset instead). Kills
    /// snapshots scale with last-hour ship kills.
    pub fn severity(&self) -> f64 {
        if self.clear {
            return 0.0;
        }
        let mut severity = match self.source {
            IntelSource::Chat => 0.45,
            IntelSource::SystemKills => kills_severity(i64::from(self.hostile_count.unwrap_or(0))),
        };
        severity += 0.10 * f64::from(self.ships.len().min(2) as u32);
        if let Some(count) = self
            .hostile_count
            .filter(|_| self.source == IntelSource::Chat)
        {
            severity += 0.03 * f64::from(count.min(10));
        }
        if self.gatecamp {
            severity += 0.15;
        }
        if self.smartbomb {
            severity += 0.15;
        }
        if self.dictor {
            severity += 0.10;
        }
        severity.clamp(0.0, 1.0)
    }
}

/// Severity of one kills-snapshot entry before decay:
/// a floor for any admitted snapshot plus a capped
/// per-kill ramp. Pure function of the count so the
/// replaceable snapshot can never stack with itself
/// across polls (#647 repair).
pub fn kills_severity(ship_kills: i64) -> f64 {
    (0.30 + f64::from(ship_kills.clamp(0, 20) as i32) * 0.02).clamp(0.0, 1.0)
}

/// Recency weight for one report age: exponential decay
/// with [`THREAT_HALF_LIFE_SECS`], exactly zero past the
/// 30-minute window, and zero for future timestamps a
/// skewed log clock might produce.
pub fn decay_weight(age_secs: i64) -> f64 {
    if !(0..=THREAT_WINDOW_SECS).contains(&age_secs) {
        return 0.0;
    }
    0.5_f64.powf(age_secs as f64 / THREAT_HALF_LIFE_SECS)
}

/// Threat band label for a decayed score (legend copy).
pub fn threat_band(score: f32) -> &'static str {
    if score >= 0.75 {
        "Critical"
    } else if score >= 0.45 {
        "Elevated"
    } else if score >= 0.20 {
        "Watch"
    } else if score > 0.0 {
        "Fading"
    } else {
        "Clear"
    }
}

/// One admitted row of the latest public kills
/// snapshot, name-resolved at admission (#647 repair).
#[derive(Debug, Clone, PartialEq)]
pub struct KillsEntry {
    pub system_id: i64,
    pub system_name: String,
    pub ship_kills: i64,
}

/// Session-only derived intel: capped reports, decayed
/// per-system scores, and the route-avoidance toggle.
/// Memory only — never persisted, cleared wholesale on
/// demo/mode switches by the state reset. Kills
/// enrichment is replaceable per-system state (one
/// snapshot, overwritten on each landing), never events
/// in the chat ring: re-polling identical hourly data
/// can neither stack scores nor evict chat reports.
#[derive(Debug, Clone, Default)]
pub struct IntelState {
    reports: Vec<IntelReport>,
    /// Latest kills snapshot `(landed_unix, by_system)`.
    kills_snapshot: Option<(i64, HashMap<i64, KillsEntry>)>,
    /// Bumped on every ingest so the Star Map instance
    /// cache can key threat layers without hashing.
    pub generation: u64,
    /// `Avoid Threatened Systems` router opt-in (issue:
    /// documented, default off).
    pub avoid_threatened: bool,
    pub kills_status: String,
}

impl IntelState {
    pub fn reports(&self) -> &[IntelReport] {
        &self.reports
    }

    pub fn ingest(&mut self, report: IntelReport) {
        tracing::debug!(
            "[INTEL] report system={} clear={} ships={} source={:?}",
            report.system_name,
            report.clear,
            report.ships.len(),
            report.source
        );
        self.reports.push(report);
        if self.reports.len() > INTEL_REPORT_CAP {
            let excess = self.reports.len() - INTEL_REPORT_CAP;
            self.reports.drain(..excess);
        }
        self.generation = self.generation.wrapping_add(1);
    }

    /// Number of systems in the current kills snapshot.
    pub fn kills_snapshot_len(&self) -> usize {
        self.kills_snapshot
            .as_ref()
            .map(|(_, map)| map.len())
            .unwrap_or(0)
    }

    /// Drop everything (mode switch / demo entry-exit).
    /// Fetch-clock state is NOT here (#647 repair): the
    /// rate limit lives in the shell and survives this.
    pub fn clear(&mut self) {
        self.reports.clear();
        self.kills_snapshot = None;
        self.generation = self.generation.wrapping_add(1);
        self.kills_status.clear();
    }

    /// Decayed threat for one system at `now_unix`:
    /// noisy-OR over hostile chat reports after the
    /// system's most recent clear, combined with the
    /// current kills snapshot as ONE corroborating term
    /// (suppressed when a later chat clear post-dates
    /// the snapshot), so independent sightings stack
    /// toward 1.0 without ever exceeding it and
    /// re-polling identical hourly data changes nothing.
    pub fn score(&self, system_id: i64, now_unix: i64) -> f32 {
        let last_clear = self
            .reports
            .iter()
            .filter(|report| report.system_id == system_id && report.clear)
            .map(|report| report.at_unix)
            .max();
        let mut clear_of_threat = 1.0_f64;
        for report in &self.reports {
            if report.system_id != system_id || report.clear {
                continue;
            }
            if last_clear.is_some_and(|cleared_at| report.at_unix <= cleared_at) {
                continue;
            }
            let weight = decay_weight(now_unix - report.at_unix);
            if weight <= 0.0 {
                continue;
            }
            clear_of_threat *= 1.0 - report.severity() * weight;
        }
        if let Some((landed_at, entries)) = &self.kills_snapshot {
            let after_clear = last_clear.is_none_or(|cleared_at| *landed_at > cleared_at);
            if after_clear {
                if let Some(entry) = entries.get(&system_id) {
                    let weight = decay_weight(now_unix - landed_at);
                    if weight > 0.0 {
                        clear_of_threat *= 1.0 - kills_severity(entry.ship_kills) * weight;
                    }
                }
            }
        }
        (1.0 - clear_of_threat).clamp(0.0, 1.0) as f32
    }

    /// Every system with a live (non-negligible) threat,
    /// for the Star Map pulse layer and router weights.
    pub fn threat_map(&self, now_unix: i64) -> HashMap<i64, f32> {
        let mut systems: HashSet<i64> = HashSet::new();
        for report in &self.reports {
            systems.insert(report.system_id);
        }
        if let Some((_, entries)) = &self.kills_snapshot {
            systems.extend(entries.keys().copied());
        }
        let mut map = HashMap::new();
        for system_id in systems {
            let score = self.score(system_id, now_unix);
            if score > 0.01 {
                map.insert(system_id, score);
            }
        }
        map
    }

    /// Feed rows: one row per tracked system with its
    /// current combined decayed score, hottest first.
    /// The newest chat report fronts the row while it is
    /// inside the window; kills-only (or kills-fresher)
    /// systems front a synthesized kills record. Systems
    /// whose newest chat record is an in-window clear
    /// still list (as a Clear row); fully decayed systems
    /// drop.
    pub fn feed(&self, now_unix: i64) -> Vec<FeedEntry> {
        let mut latest: HashMap<i64, &IntelReport> = HashMap::new();
        for report in &self.reports {
            let entry = latest.entry(report.system_id).or_insert(report);
            if report.at_unix >= entry.at_unix {
                *entry = report;
            }
        }
        let mut systems: HashSet<i64> = latest.keys().copied().collect();
        if let Some((_, entries)) = &self.kills_snapshot {
            systems.extend(entries.keys().copied());
        }
        let mut entries: Vec<FeedEntry> = Vec::new();
        for system_id in systems {
            let score = self.score(system_id, now_unix);
            let chat = latest.get(&system_id).copied();
            let chat_in_window = chat.is_some_and(|report| {
                (0..=THREAT_WINDOW_SECS).contains(&(now_unix - report.at_unix))
            });
            let clear_row = chat_in_window && chat.is_some_and(|report| report.clear);
            if score <= 0.01 && !clear_row {
                continue;
            }
            let report = match (chat, chat_in_window) {
                (Some(report), true) => report.clone(),
                _ => match &self.kills_snapshot {
                    Some((landed_at, by_system)) => match by_system.get(&system_id) {
                        Some(entry) => kills_feed_report(entry, *landed_at),
                        None => continue,
                    },
                    None => continue,
                },
            };
            entries.push(FeedEntry { report, score });
        }
        entries.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.report.at_unix.cmp(&a.report.at_unix))
                .then_with(|| a.report.system_name.cmp(&b.report.system_name))
        });
        entries
    }

    /// Channels present in the derived records (filter
    /// choices), sorted for stable rendering.
    pub fn channels(&self) -> Vec<String> {
        let mut channels: Vec<String> = Vec::new();
        for report in &self.reports {
            if let Some(channel) = &report.channel {
                if !channels.contains(channel) {
                    channels.push(channel.clone());
                }
            }
        }
        channels.sort();
        channels
    }

    /// Replace kills state with one public snapshot
    /// (#647 repair). Names resolve against the universe
    /// graph (unknown ids skipped, never rendered raw).
    /// Admission: `ship_kills >= KILLS_FEED_THRESHOLD`,
    /// or `>= KILLS_TRACKED_MIN_SHIP_KILLS` for systems
    /// already tracked from chat; zero-kill ratting rows
    /// never enter. The previous snapshot is discarded
    /// whole — identical hourly data re-landing changes
    /// no score and touches no chat record.
    pub fn apply_kills(&mut self, kills: &[SystemKills], graph: &UniverseGraph, at_unix: i64) {
        let tracked: HashSet<i64> = self.reports.iter().map(|report| report.system_id).collect();
        let mut by_system: HashMap<i64, KillsEntry> = HashMap::new();
        for kill in kills {
            let admitted = kill.ship_kills >= KILLS_FEED_THRESHOLD
                || (tracked.contains(&kill.system_id)
                    && kill.ship_kills >= KILLS_TRACKED_MIN_SHIP_KILLS);
            if !admitted {
                continue;
            }
            let Some(node) = graph
                .index_of(kill.system_id)
                .and_then(|index| graph.node(index))
            else {
                continue;
            };
            by_system.insert(
                kill.system_id,
                KillsEntry {
                    system_id: kill.system_id,
                    system_name: node.name.clone(),
                    ship_kills: kill.ship_kills,
                },
            );
        }
        let admitted = by_system.len();
        self.kills_snapshot = Some((at_unix, by_system));
        self.generation = self.generation.wrapping_add(1);
        tracing::info!(
            "[INTEL] system kills applied snapshots={} admitted={}",
            kills.len(),
            admitted
        );
    }

    /// Invented demo records (offline, derived-only like
    /// live intel) so the demo feed and Star Map pulses
    /// show real shapes against the fixed demo anchor.
    pub fn seed_demo(&mut self, anchor_unix: i64) {
        // System ids/names from the bundled SDE extract.
        let demo = [
            IntelReport {
                system_id: 30_005_196,
                system_name: "Ahbazon".to_string(),
                gate_system_name: Some("Hykkota".to_string()),
                ships: vec!["Machariel".to_string(), "Lachesis".to_string()],
                hostile_count: Some(3),
                clear: false,
                gatecamp: true,
                smartbomb: true,
                dictor: false,
                source: IntelSource::Chat,
                channel: Some("Demo Intel".to_string()),
                at_unix: anchor_unix - 4 * 60,
            },
            IntelReport {
                system_id: 30_002_813,
                system_name: "Tama".to_string(),
                gate_system_name: None,
                ships: vec!["Sabre".to_string()],
                hostile_count: None,
                clear: false,
                gatecamp: false,
                smartbomb: false,
                dictor: true,
                source: IntelSource::Chat,
                channel: Some("Demo Intel".to_string()),
                at_unix: anchor_unix - 12 * 60,
            },
            IntelReport {
                system_id: 30_000_142,
                system_name: "Jita".to_string(),
                gate_system_name: None,
                ships: Vec::new(),
                hostile_count: None,
                clear: true,
                gatecamp: false,
                smartbomb: false,
                dictor: false,
                source: IntelSource::Chat,
                channel: Some("Demo Intel".to_string()),
                at_unix: anchor_unix - 2 * 60,
            },
        ];
        for report in demo {
            self.ingest(report);
        }
        self.kills_status = "Demo mode: kills lookups off (no network).".to_string();
        tracing::info!("[INTEL] demo intel seeded records={}", self.reports.len());
    }
}

/// One feed row: newest derived record + live score.
#[derive(Debug, Clone, PartialEq)]
pub struct FeedEntry {
    pub report: IntelReport,
    pub score: f32,
}

/// Synthesize the feed record for a kills-only system:
/// same derived-only shape as a chat record, with the
/// ship-kill count in `hostile_count` (the view labels
/// it "ship kills" for this source).
fn kills_feed_report(entry: &KillsEntry, at_unix: i64) -> IntelReport {
    IntelReport {
        system_id: entry.system_id,
        system_name: entry.system_name.clone(),
        gate_system_name: None,
        ships: Vec::new(),
        hostile_count: Some(entry.ship_kills.clamp(0, i64::from(u32::MAX)) as u32),
        clear: false,
        gatecamp: false,
        smartbomb: false,
        dictor: false,
        source: IntelSource::SystemKills,
        channel: None,
        at_unix,
    }
}

// ---------------------------------------------------------------------
// Chat-line parser.
// ---------------------------------------------------------------------

struct Token {
    raw: String,
    lower: String,
    /// The original word ended in `?` (captured BEFORE
    /// punctuation trimming, #647 repair): a questioned
    /// word asserts nothing — "Ahbazon clear?" asks, it
    /// does not clear.
    questioned: bool,
}

fn tokenize(body: &str) -> Vec<Token> {
    body.split_whitespace()
        .map(|word| {
            let questioned = word.trim_end_matches([',', '.', '!', ';']).ends_with('?');
            let trimmed = word.trim_matches(|ch: char| {
                matches!(
                    ch,
                    ',' | '.'
                        | '!'
                        | '?'
                        | ';'
                        | ':'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '<'
                        | '>'
                        | '"'
                        | '\''
                )
            });
            Token {
                raw: trimmed.to_string(),
                lower: trimmed.to_ascii_lowercase(),
                questioned,
            }
        })
        .filter(|token| !token.raw.is_empty())
        .collect()
}

fn is_capitalized(token: &Token) -> bool {
    token
        .raw
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_uppercase())
}

/// Longest-first, non-overlapping n-gram scan of the
/// token stream against a normalized-name index.
/// Returns (first token, token count, value) matches in
/// stream order.
fn scan_ngrams<V: Clone>(
    tokens: &[Token],
    index: &HashMap<String, V>,
    max_words: usize,
) -> Vec<(usize, usize, V)> {
    let mut matches = Vec::new();
    let mut index_at = 0usize;
    while index_at < tokens.len() {
        let mut found: Option<(usize, V)> = None;
        let longest = max_words.min(tokens.len() - index_at);
        for len in (1..=longest).rev() {
            let phrase = tokens[index_at..index_at + len]
                .iter()
                .map(|token| token.lower.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            if let Some(value) = index.get(&phrase) {
                found = Some((len, value.clone()));
                break;
            }
        }
        match found {
            Some((len, value)) => {
                matches.push((index_at, len, value));
                index_at += len;
            }
            None => index_at += 1,
        }
    }
    matches
}

/// Deterministic intel-line parser over the universe
/// name index and the bundled hull catalogue. Built once
/// (shell-cached); parsing itself allocates no indexes.
pub struct IntelParser {
    /// Normalized system name -> (system id, canonical name).
    systems: HashMap<String, (i64, String)>,
    max_system_words: usize,
    /// Normalized hull name -> canonical hull name
    /// (fitting category 6 rows only, so module names
    /// never read as ships on grid).
    ships: HashMap<String, String>,
    max_ship_words: usize,
    /// Normalized single-token system names needing
    /// capitalization + context (see the class rule at
    /// [`ENGLISH_WORD_SYSTEMS`]), derived from the real
    /// indexes at construction.
    ambiguous: HashSet<String>,
    /// Normalized names that are BOTH a system and a
    /// hull (Naga): never resolved as the system on a
    /// span already read as the hull.
    hull_collisions: HashSet<String>,
}

impl IntelParser {
    pub fn new(graph: &UniverseGraph, types: &FittingTypes) -> Self {
        let mut systems = HashMap::new();
        let mut max_system_words = 1usize;
        for node in graph.nodes() {
            let key = node.name.trim().to_ascii_lowercase();
            max_system_words = max_system_words.max(key.split_whitespace().count());
            systems
                .entry(key)
                .or_insert_with(|| (node.system_id, node.name.clone()));
        }
        let mut ships: HashMap<String, String> = HashMap::new();
        let mut max_ship_words = 1usize;
        for row in types.types.iter().filter(|row| row.category_id == 6) {
            let key = crate::names::fitting_types::normalize_type_name(&row.name);
            max_ship_words = max_ship_words.max(key.split_whitespace().count());
            ships.entry(key).or_insert_with(|| row.name.clone());
        }
        let hull_collisions: HashSet<String> = systems
            .keys()
            .filter(|key| ships.contains_key(key.as_str()))
            .cloned()
            .collect();
        let ambiguous: HashSet<String> = systems
            .keys()
            .filter(|key| {
                !key.contains(' ')
                    && (key.chars().count() <= 4
                        || ENGLISH_WORD_SYSTEMS.contains(&key.as_str())
                        || TRAP_SYSTEM_WORDS.contains(&key.as_str())
                        || hull_collisions.contains(key.as_str()))
            })
            .cloned()
            .collect();
        tracing::info!(
            "[INTEL] parser index ready systems={} hulls={} ambiguous={} hull_collisions={}",
            systems.len(),
            ships.len(),
            ambiguous.len(),
            hull_collisions.len()
        );
        Self {
            systems,
            max_system_words,
            ships,
            max_ship_words,
            ambiguous,
            hull_collisions,
        }
    }

    /// Parse one chat line body into a derived record.
    /// `None` means the line carries no actionable intel
    /// (no confident system, no hostile/clear signal) and
    /// is dropped whole — the caller keeps no copy.
    pub fn parse_line(
        &self,
        body: &str,
        channel: Option<&str>,
        at_unix: i64,
    ) -> Option<IntelReport> {
        let tokens = tokenize(body);
        if tokens.is_empty() {
            return None;
        }
        let has_token = |word: &str| tokens.iter().any(|token| token.lower == word);
        let ship_matches = scan_ngrams(&tokens, &self.ships, self.max_ship_words);
        let mut ships: Vec<String> = Vec::new();
        for (_, _, name) in &ship_matches {
            if !ships.contains(name) {
                ships.push(name.clone());
            }
        }
        let hostile_count = parse_hostile_count(&tokens);
        // Clear semantics (#647 repair): a reset must be
        // an unnegated, unquestioned assertion with no
        // hostile signal in the same line. Danger is the
        // safe failure direction for a threat detector —
        // "Ahbazon not clear, 5 reds" warns, "Ahbazon
        // clear?" asks; neither may wipe a live threat.
        let camp_word = has_token("camp") || has_token("camping") || has_token("gatecamp");
        let smartbomb_word = has_token("smartbomb") || has_token("smartbombs");
        let dictor_word = has_token("dictor")
            || has_token("interdictor")
            || has_token("bubbled")
            || has_token("bubble");
        let hostile_words = !ships.is_empty()
            || hostile_count.is_some()
            || camp_word
            || smartbomb_word
            || dictor_word;
        let line_is_question = body.trim_end().ends_with('?');
        let mut has_clear = false;
        let mut clear_negated = false;
        let mut clear_questioned = false;
        for (index, token) in tokens.iter().enumerate() {
            if !matches!(token.lower.as_str(), "clr" | "clear" | "cleared") {
                continue;
            }
            has_clear = true;
            if token.questioned || line_is_question {
                clear_questioned = true;
            }
            let prev1 = index
                .checked_sub(1)
                .map(|prior| tokens[prior].lower.as_str());
            let prev2 = index
                .checked_sub(2)
                .map(|prior| tokens[prior].lower.as_str());
            if matches!(
                prev1,
                Some("not" | "no" | "never" | "isn't" | "isnt" | "ain't" | "aint")
            ) || matches!(prev2, Some("not" | "never" | "isn't" | "isnt"))
            {
                clear_negated = true;
            }
        }
        let clear = has_clear && !clear_negated && !clear_questioned && !hostile_words;
        let context = !ships.is_empty()
            || hostile_count.is_some()
            || clear
            || has_token("gate")
            || has_token("gates")
            || has_token("camp")
            || has_token("camping")
            || has_token("gatecamp")
            || has_token("reds")
            || has_token("red")
            || has_token("neuts")
            || has_token("hostile")
            || has_token("hostiles")
            || has_token("smartbomb")
            || has_token("dictor")
            || has_token("bubbled");

        let phrase_at = |start: usize, len: usize| {
            tokens[start..start + len]
                .iter()
                .map(|token| token.lower.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let spans_overlap = |a_start: usize, a_len: usize, b_start: usize, b_len: usize| {
            a_start < b_start + b_len && b_start < a_start + a_len
        };
        let system_matches: Vec<(usize, usize, (i64, String))> =
            scan_ngrams(&tokens, &self.systems, self.max_system_words)
                .into_iter()
                .filter(|(start, len, _)| {
                    let phrase = phrase_at(*start, *len);
                    // A hull-colliding name already read
                    // as the ship on this span is the
                    // ship, never also the system.
                    if self.hull_collisions.contains(&phrase)
                        && ship_matches.iter().any(|(ship_start, ship_len, _)| {
                            spans_overlap(*start, *len, *ship_start, *ship_len)
                        })
                    {
                        return false;
                    }
                    !self.ambiguous.contains(&phrase)
                        || (tokens.get(*start).is_some_and(is_capitalized) && context)
                })
                .collect();
        let (primary_start, _, (system_id, system_name)) = system_matches.first()?.clone();
        let _ = primary_start;

        let gate_system_name = system_matches
            .iter()
            .skip(1)
            .find_map(|(start, len, (_, name))| {
                tokens
                    .get(start + len)
                    .is_some_and(|next| next.lower == "gate" || next.lower == "gates")
                    .then(|| name.clone())
            });

        let smartbomb = smartbomb_word;
        let dictor = dictor_word
            || ships
                .iter()
                .any(|ship| DICTOR_HULLS.contains(&ship.to_ascii_lowercase().as_str()));
        let gatecamp = camp_word
            || ((has_token("gate") || has_token("gates"))
                && (!ships.is_empty() || hostile_count.is_some()));
        // A negated clear ("Rancer is not clear") is
        // itself a hostile statement.
        let hostile_signal = !ships.is_empty()
            || hostile_count.is_some()
            || gatecamp
            || smartbomb
            || dictor
            || clear_negated
            || has_token("reds")
            || has_token("hostile")
            || has_token("hostiles");
        if !clear && !hostile_signal {
            tracing::debug!("[INTEL] line dropped: system without intel signal");
            return None;
        }
        let report = IntelReport {
            system_id,
            system_name,
            gate_system_name,
            ships,
            hostile_count,
            clear,
            gatecamp: gatecamp && !clear,
            smartbomb: smartbomb && !clear,
            dictor: dictor && !clear,
            source: IntelSource::Chat,
            channel: channel.map(str::to_string),
            at_unix,
        };
        tracing::debug!(
            "[INTEL] parsed system={} clear={} ships={} camp={}",
            report.system_name,
            report.clear,
            report.ships.len(),
            report.gatecamp
        );
        Some(report)
    }

    /// Parse one daemon event. Only ChatLog chat lines
    /// from fused channels are intel; gamelog/combat
    /// lines never enter fusion.
    pub fn parse_event(&self, event: &LogEvent, received_unix: i64) -> Option<IntelReport> {
        if event.source != LogSource::ChatLog || event.kind != LogEventKind::Chat {
            return None;
        }
        if !channel_fuses_intel(event.channel.as_deref()) {
            tracing::debug!("[INTEL] chat line skipped: channel not fused");
            return None;
        }
        let at_unix = event
            .timestamp
            .as_deref()
            .and_then(parse_log_timestamp)
            .unwrap_or(received_unix);
        self.parse_line(&event.body, event.channel.as_deref(), at_unix)
    }
}

/// Whether a chat channel feeds threat fusion at all
/// (#647 repair). Local, Rookie Help, and trade-named
/// channels are excluded by default: hull names are
/// hostile signals to the parser, so market chatter
/// ("WTS Machariel in Jita") must never raise a pulse.
/// Unnamed events fuse (fixtures, direct parses).
/// Matching is on the channel label only — content is
/// never inspected for this decision beyond the parse
/// the caller already runs.
pub fn channel_fuses_intel(channel: Option<&str>) -> bool {
    let Some(raw) = channel else {
        return true;
    };
    let name = raw.trim().to_ascii_lowercase();
    !(name == "local" || name == "rookie help" || name.contains("trade"))
}

/// `+5` and `3 reds` style hostile counts.
fn parse_hostile_count(tokens: &[Token]) -> Option<u32> {
    for (index, token) in tokens.iter().enumerate() {
        if let Some(rest) = token.raw.strip_prefix('+') {
            if let Ok(count) = rest.parse::<u32>() {
                if count > 0 {
                    return Some(count);
                }
            }
        }
        if let Ok(count) = token.lower.parse::<u32>() {
            let next_is_hostile_word = tokens.get(index + 1).is_some_and(|next| {
                matches!(
                    next.lower.as_str(),
                    "red" | "reds" | "neut" | "neuts" | "hostile" | "hostiles"
                )
            });
            if count > 0 && next_is_hostile_word {
                return Some(count);
            }
        }
    }
    None
}

/// EVE log timestamps (`2026.11.28 10:01:02`, UTC) to
/// unix seconds. Malformed stamps return `None` and the
/// caller falls back to receipt time.
pub fn parse_log_timestamp(stamp: &str) -> Option<i64> {
    let parsed = chrono::NaiveDateTime::parse_from_str(stamp.trim(), "%Y.%m.%d %H:%M:%S").ok()?;
    Some(parsed.and_utc().timestamp())
}

// ---------------------------------------------------------------------
// Public system-kills enrichment (rate-limited, chat-blind).
// ---------------------------------------------------------------------

/// One row of the public ESI `GET /universe/system_kills/`
/// response: last-hour kill counts for one system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
pub struct SystemKills {
    pub system_id: i64,
    #[serde(default)]
    pub ship_kills: i64,
    #[serde(default)]
    pub npc_kills: i64,
    #[serde(default)]
    pub pod_kills: i64,
}

/// Parse an ESI system-kills body. Rows without a usable
/// system id are dropped; malformed JSON is an error the
/// caller tolerates (prior intel stays).
pub fn parse_system_kills(body: &str) -> Result<Vec<SystemKills>, String> {
    let rows: Vec<SystemKills> =
        serde_json::from_str(body).map_err(|error| format!("kills parse failed: {error}"))?;
    let rows: Vec<SystemKills> = rows.into_iter().filter(|row| row.system_id > 0).collect();
    tracing::debug!("[INTEL] system kills parsed rows={}", rows.len());
    Ok(rows)
}

/// URL of the public kills lookup. Carries no system id
/// and no chat content: ESI returns the universe list.
pub fn system_kills_url() -> String {
    format!(
        "{}/universe/system_kills/?datasource={}",
        EveConfig::ESI_BASE_URL,
        EveConfig::DATASOURCE
    )
}

/// One kills HTTP response as the fetch path consumes
/// it: body text plus the parsed `Expires` instant
/// (ESI caches this endpoint hourly; honoring it is
/// the polite-client contract on top of the 60 s
/// floor).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KillsResponse {
    pub body: String,
    pub expires_unix: Option<i64>,
}

/// Transport seam so tests count HTTP calls without a
/// network AND production runs through the same code
/// (#647 repair: the old sync seam was test-only while
/// the shell hand-built its own client). Implementations
/// must send `user_agent` (the fetch passes
/// [`EveConfig::USER_AGENT`]).
pub trait KillsTransport: Send + Sync {
    fn get(
        &self,
        url: &str,
        user_agent: &str,
    ) -> impl std::future::Future<Output = Result<KillsResponse, String>> + Send;
}

/// Production reqwest transport (rustls): builds its
/// client per call with a hard
/// [`KILLS_REQUEST_TIMEOUT_SECS`] timeout, sends the
/// ESI compatibility-date header, and surfaces the
/// response `Expires` as unix seconds.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReqwestKillsTransport;

impl KillsTransport for ReqwestKillsTransport {
    async fn get(&self, url: &str, user_agent: &str) -> Result<KillsResponse, String> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(KILLS_REQUEST_TIMEOUT_SECS))
            .user_agent(user_agent)
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .get(url)
            .header("X-Compatibility-Date", EveConfig::esi_compatibility_date())
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status();
        let expires_unix = response
            .headers()
            .get(reqwest::header::EXPIRES)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_http_expires);
        let body = response.text().await.map_err(|error| error.to_string())?;
        if !status.is_success() {
            return Err(format!("kills lookup HTTP {status}"));
        }
        Ok(KillsResponse { body, expires_unix })
    }
}

/// Parse an HTTP `Expires` date (RFC 2822, GMT) to unix
/// seconds; anything malformed is `None` and the 60 s
/// floor alone governs.
pub fn parse_http_expires(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc2822(value.trim())
        .ok()
        .map(|parsed| parsed.timestamp())
}

/// Fetch + parse one kills snapshot through the shared
/// transport seam: the production spawn and the tests
/// run this exact function. The request carries no
/// system id and no chat content.
pub async fn fetch_system_kills<T: KillsTransport>(
    transport: &T,
) -> Result<(Vec<SystemKills>, Option<i64>), String> {
    tracing::info!("[INTEL] system kills lookup started");
    let response = transport
        .get(&system_kills_url(), EveConfig::USER_AGENT)
        .await?;
    Ok((parse_system_kills(&response.body)?, response.expires_unix))
}

/// Whether a kills lookup may spawn at all: live mode
/// only (demo makes zero network calls), one in flight
/// at most, at least [`KILLS_MIN_INTERVAL_SECS`] since
/// the last fetch started, and never before the last
/// response's `Expires` instant when one was reported.
pub fn may_fetch_kills(
    demo: bool,
    in_flight: bool,
    last_fetch_unix: Option<i64>,
    expires_unix: Option<i64>,
    now_unix: i64,
) -> bool {
    if demo || in_flight {
        return false;
    }
    if let Some(expires) = expires_unix {
        if now_unix < expires {
            return false;
        }
    }
    match last_fetch_unix {
        None => true,
        Some(last) => now_unix - last >= KILLS_MIN_INTERVAL_SECS,
    }
}

/// Shell-owned kills fetch clock (#647 repair): lives
/// OUTSIDE per-character intel state so character and
/// mode switches can never reset the rate limit or
/// orphan the single-flight flag. `begin_fetch` stamps
/// the clock and returns the landing generation; a
/// landing whose generation is no longer current must
/// be dropped whole.
#[derive(Debug, Clone, Copy, Default)]
pub struct KillsRateLimit {
    pub last_fetch_unix: Option<i64>,
    pub expires_unix: Option<i64>,
    pub generation: u64,
}

impl KillsRateLimit {
    pub fn may_fetch(&self, demo: bool, in_flight: bool, now_unix: i64) -> bool {
        may_fetch_kills(
            demo,
            in_flight,
            self.last_fetch_unix,
            self.expires_unix,
            now_unix,
        )
    }

    /// Stamp a fetch start and return its landing
    /// generation.
    pub fn begin_fetch(&mut self, now_unix: i64) -> u64 {
        self.last_fetch_unix = Some(now_unix);
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    /// Whether `generation` is still the live fetch.
    pub fn is_current(&self, generation: u64) -> bool {
        generation == self.generation
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::starmap::graph::SystemNode;

    pub(crate) const NOW: i64 = 1_800_000_000;

    pub(crate) fn fixture_graph() -> UniverseGraph {
        let node = |system_id: i64, name: &str| SystemNode {
            system_id,
            name: name.to_string(),
            region_id: 10_000_002,
            security: 0.5,
            position_m: [0.0, 0.0, 0.0],
        };
        UniverseGraph::from_parts(
            vec![
                node(30_005_196, "Ahbazon"),
                node(30_000_134, "Hykkota"),
                node(30_000_142, "Jita"),
                node(30_003_271, "Poitot"),
                node(30_001_372, "Kino"),
                node(30_002_813, "Tama"),
                node(30_002_718, "Rancer"),
                node(30_005_000, "Old Man Star"),
                node(30_000_144, "Perimeter"),
            ],
            Vec::new(),
        )
    }

    /// The real bundled parser (#647 repair): fixture
    /// expectations are only meaningful against the
    /// actual 8,490-system universe and 404-hull
    /// catalogue, where the English-word and
    /// hull-collision traps actually exist.
    pub(crate) fn parser() -> &'static IntelParser {
        static SHARED: std::sync::OnceLock<IntelParser> = std::sync::OnceLock::new();
        SHARED.get_or_init(|| {
            let graph = UniverseGraph::shared_bundled().expect("bundled universe");
            let types = FittingTypes::shared_bundled().expect("bundled catalogue");
            IntelParser::new(&graph, &types)
        })
    }

    fn parse(body: &str) -> Option<IntelReport> {
        parser().parse_line(body, Some("Intel"), NOW)
    }

    #[test]
    fn intel_fusion_fixture_lines_classify() {
        // 1: canonical gatecamp report from the issue.
        let report = parse("Ahbazon Machariel + Lachesis hykkota gate").expect("issue fixture");
        assert_eq!(report.system_name, "Ahbazon");
        assert_eq!(report.gate_system_name.as_deref(), Some("Hykkota"));
        assert_eq!(report.ships, ["Machariel", "Lachesis"]);
        assert!(report.gatecamp);
        assert!(!report.clear);
        // 2: clr reset.
        let clear = parse("Ahbazon clr").expect("clr fixture");
        assert!(clear.clear);
        assert_eq!(clear.severity(), 0.0);
        // 3: clear long form.
        assert!(parse("Rancer clear").expect("clear").clear);
        // 4: lowercase unambiguous system + ship.
        let lower = parse("ahbazon machariel on gate").expect("lowercase ok");
        assert_eq!(lower.system_name, "Ahbazon");
        assert!(lower.gatecamp);
        // 5: smartbomb camp.
        let sb = parse("Rancer smartbomb camp on gate").expect("smartbomb");
        assert!(sb.smartbomb && sb.gatecamp);
        // 6: dictor hull implies dictor flag.
        let dictor = parse("Tama Sabre bubbled the gate").expect("dictor hull");
        assert!(dictor.dictor);
        // 7: dictor word.
        assert!(parse("Tama dictor +2 reds").expect("dictor word").dictor);
        // 8: count forms.
        assert_eq!(parse("Tama 3 reds").expect("3 reds").hostile_count, Some(3));
        assert_eq!(
            parse("Tama +5 in local").expect("+5").hostile_count,
            Some(5)
        );
        // 9: multiword hull.
        let slicer = parse("Tama Imperial Navy Slicer on scan").expect("multiword hull");
        assert_eq!(slicer.ships, ["Imperial Navy Slicer"]);
        // 10: multiword system.
        let oms = parse("Old Man Star Rifter gang").expect("multiword system");
        assert_eq!(oms.system_name, "Old Man Star");
        // 11: module name is not a ship: no hostile signal.
        assert!(parse("Jita Damage Control II prices are wild").is_none());
        // 12: bare travel chatter with a system: no signal.
        assert!(parse("heading to Jita tomorrow for the market").is_none());
        // 13: status question about a system: no signal.
        assert!(parse("Ahbazon status?").is_none());
        // 14-18: ambiguous English traps need capitalization AND context.
        assert!(
            parse("that kino was great last night").is_none(),
            "lowercase trap"
        );
        assert!(
            parse("Kino was great last night").is_none(),
            "capitalized, no context"
        );
        assert!(
            parse("scaling the perimeter fence took all day").is_none(),
            "both trap words, lowercase, no context"
        );
        let kino = parse("Kino Sabre on gate").expect("ambiguous with cap + context");
        assert_eq!(kino.system_name, "Kino");
        assert!(kino.dictor);
        let perimeter = parse("Perimeter clr").expect("ambiguous clear with cap + clr");
        assert!(perimeter.clear);
        assert!(
            parse("poitot is the only named system in the region, fun fact").is_none(),
            "lowercase poitot trivia"
        );
        let poitot = parse("Poitot Machariel gatecamp").expect("ambiguous camp");
        assert_eq!(poitot.system_name, "Poitot");
        assert!(poitot.gatecamp);
        // 19: hostile count alone (no hulls named).
        let reds = parse("Rancer 6 hostiles").expect("count only");
        assert_eq!(reds.hostile_count, Some(6));
        // 20: hostile words alongside clr never clear
        // (#647 repair): failing toward danger is the
        // safe direction for a threat detector.
        let contested = parse("Ahbazon camp clr now").expect("camp word blocks reset");
        assert!(!contested.clear && contested.gatecamp);
        // 21: no system at all.
        assert!(parse("reds incoming somewhere, heads up").is_none());
        // 22: punctuation around names still resolves.
        let punct = parse("Ahbazon: Machariel, Lachesis (hykkota gate)").expect("punctuation");
        assert_eq!(punct.ships.len(), 2);
        assert_eq!(punct.gate_system_name.as_deref(), Some("Hykkota"));
    }

    #[test]
    fn negated_or_questioned_clear_never_resets() {
        // P1-1 regression set: "not clear" WARNS, and a
        // question asserts nothing.
        let negated = parse("Rancer is not clear").expect("negated clear is hostile");
        assert!(!negated.clear);
        assert_eq!(negated.system_name, "Rancer");
        let negated_counts = parse("Ahbazon not clear, 5 reds on gate").expect("negated counts");
        assert!(!negated_counts.clear);
        assert_eq!(negated_counts.hostile_count, Some(5));
        assert_eq!(negated_counts.system_name, "Ahbazon");
        let negated_isnt = parse("Rancer isn't clear").expect("isn't clear is hostile");
        assert!(!negated_isnt.clear);
        assert!(parse("Ahbazon clear?").is_none(), "question is not a reset");
        assert!(
            parse("is Ahbazon clear?").is_none(),
            "question is not a reset"
        );
        // State level: a negated line after a hostile
        // report leaves the threat intact (no wipe).
        let mut state = IntelState::default();
        state.ingest(parse("Ahbazon Machariel gatecamp").expect("hostile seeds threat"));
        let before = state.score(30_005_196, NOW);
        assert!(before > 0.0);
        state.ingest(negated_counts);
        assert!(
            state.score(30_005_196, NOW) >= before,
            "negation must not wipe"
        );
        // And ships riding alongside clr block the reset.
        let with_ships = parse("Ahbazon clr, Machariel still here").expect("ships block reset");
        assert!(!with_ships.clear);
    }

    #[test]
    fn real_universe_english_and_hull_collisions_do_not_pulse() {
        // P1-2 probe lines against the REAL bundled
        // universe (review probes): ordinary English and
        // hull mentions must never raise a system threat.
        for line in [
            "exit gate camped by a Sabre",
            "pain train incoming, 5 reds on gate",
            "half the gang is in Catalysts, 5 reds",
            "the van has 3 reds behind it",
            "Naga on gate",
        ] {
            assert!(
                parse(line).is_none(),
                "must not fuse anything from {line:?}"
            );
        }
        // Capitalized + context still works for the real
        // systems those words also name.
        let exit_report = parse("Exit gatecamp, 2 reds").expect("Exit system resolves when meant");
        assert_eq!(exit_report.system_name, "Exit");
        assert!(exit_report.gatecamp);
        // Hull collision resolves when a real system is named too.
        let naga_ship = parse("Ahbazon Naga on gate").expect("Naga hull in a named system");
        assert_eq!(naga_ship.system_name, "Ahbazon");
        assert_eq!(naga_ship.ships, ["Naga"]);
    }

    #[test]
    fn ambiguous_word_lists_name_only_real_systems() {
        // Dead entries (the old "scaling") must fail here.
        let p = parser();
        for word in ENGLISH_WORD_SYSTEMS.iter().chain(TRAP_SYSTEM_WORDS.iter()) {
            assert!(
                p.systems.contains_key(*word),
                "{word:?} is not a system in the bundled universe"
            );
        }
        assert!(!p.systems.contains_key("scaling"));
        assert!(p.ambiguous.contains("exit"), "short English trap in class");
        assert!(p.ambiguous.contains("poitot"), "traps stay in class");
        assert!(p.hull_collisions.contains("naga"), "Naga collides");
    }

    #[test]
    fn local_and_trade_channels_never_fuse() {
        // P2-3: market chatter in Local carries hull and
        // system names but must never raise a pulse.
        assert!(!channel_fuses_intel(Some("Local")));
        assert!(!channel_fuses_intel(Some("Rookie Help")));
        assert!(!channel_fuses_intel(Some("Jita Trade")));
        assert!(channel_fuses_intel(Some("Delve Intel")));
        assert!(channel_fuses_intel(None));
        let p = parser();
        let mut event = LogEvent {
            source: LogSource::ChatLog,
            kind: LogEventKind::Chat,
            timestamp: None,
            listener: None,
            channel: Some("Local".to_string()),
            speaker: Some("Trader".to_string()),
            body: "WTS Machariel in Ahbazon, cheap".to_string(),
        };
        assert!(
            p.parse_event(&event, NOW).is_none(),
            "Local market chatter must not fuse"
        );
        event.channel = Some("Delve Intel".to_string());
        assert!(p.parse_event(&event, NOW).is_some(), "intel channels fuse");
    }

    #[test]
    fn intel_fusion_parse_event_only_takes_chatlog_chat() {
        let p = parser();
        let chat = LogEvent {
            source: LogSource::ChatLog,
            kind: LogEventKind::Chat,
            timestamp: Some("2027.01.15 08:00:00".to_string()),
            listener: Some("Listener".to_string()),
            channel: Some("Intel".to_string()),
            speaker: Some("Some Pilot".to_string()),
            body: "Ahbazon Machariel gate".to_string(),
        };
        let report = p.parse_event(&chat, NOW).expect("chat event parses");
        assert_eq!(
            report.at_unix,
            parse_log_timestamp("2027.01.15 08:00:00").unwrap()
        );
        let mut game = chat.clone();
        game.source = LogSource::GameLog;
        game.kind = LogEventKind::Combat;
        assert!(
            p.parse_event(&game, NOW).is_none(),
            "gamelogs never enter fusion"
        );
        assert_eq!(parse_log_timestamp("not a stamp"), None);
        let mut bad_stamp = chat.clone();
        bad_stamp.timestamp = None;
        assert_eq!(
            p.parse_event(&bad_stamp, NOW)
                .expect("fallback stamp")
                .at_unix,
            NOW
        );
    }

    #[test]
    fn intel_fusion_severity_is_bounded_and_flag_weighted() {
        let bare = parse("Rancer 1 reds").expect("bare sighting");
        let camp = parse("Ahbazon Machariel + Lachesis + Sabre smartbomb gatecamp 9 reds")
            .expect("full camp");
        assert!(bare.severity() > 0.0 && bare.severity() < camp.severity());
        assert!(
            camp.severity() <= 1.0,
            "severity clamps: {}",
            camp.severity()
        );
        assert!(camp.smartbomb && camp.dictor && camp.gatecamp);
    }
}
