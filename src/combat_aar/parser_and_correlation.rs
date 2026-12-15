//! Combat-log parsing, encounter segmentation, exact
//! typed-damage allocation, actor classification, and
//! zKillboard attacker correlation (#641).
//!
//! Contract: `docs/specs/aar-zkill-attacker-correlation.md`
//! (§2 signals, §2.5 assignment, §2.6 unattributed bucket)
//! and `docs/specs/aar-per-attacker-matchup.md` (§3.3 exact
//! conservation). Damage is integer tenths everywhere in
//! this file; the only floating-point values are correlation
//! weights, held as integer thousandths so threshold
//! comparisons are exact too. Logs with `[AAR]`.

use std::collections::{HashMap, HashSet};

use crate::combat_aar::{hp_to_tenths, Tenths};
use crate::daemon::{LogEvent, LogEventKind};
use crate::names::fitting_types::{normalize_type_name, FittingTypes, NameLookup};

/// Seconds of combat silence that ends one encounter and
/// starts the next. EVE fights separated by a minute with
/// no damage either way are reviewed as separate reports.
pub const ENCOUNTER_GAP_SECONDS: i64 = 60;

// Correlation signal weights in thousandths. Values are
// the design-corrected weights (correlation design C4:
// the product spec's 0.60 name weight could never reach
// its own 0.75 Confirmed floor, and ship 0.25 + damage
// 0.20 could never reach Probable). Named constants in
// one place per R2.2.1.
pub const W_NAME: i32 = 750;
pub const W_SHIP: i32 = 300;
pub const W_WEAPON: i32 = 200;
pub const W_DAMAGE: i32 = 200;
pub const W_DAMAGE_HALF: i32 = 100;
pub const W_TIME: i32 = 150;
pub const W_SOLE: i32 = 100;

/// Confidence floor for `Confirmed` (0.75, spec §2.5).
pub const CONFIRMED_FLOOR: i32 = 750;
/// Confidence floor for `Probable` (0.50).
pub const PROBABLE_FLOOR: i32 = 500;
/// Confidence floor for `Possible` (0.30).
pub const POSSIBLE_FLOOR: i32 = 300;
/// Ambiguity margin: two candidate pairs for one actor
/// within this many thousandths assign neither (R2.5.2).
pub const AMBIGUITY_MARGIN: i32 = 100;
/// Damage-ratio gates for S-DMG (R2.3.2), as percents.
pub const DAMAGE_RATIO_FULL_PERCENT: i64 = 60;
pub const DAMAGE_RATIO_HALF_PERCENT: i64 = 35;

/// Whether a logged hit landed on the listener or left it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DamageDirection {
    Incoming,
    Outgoing,
}

/// One parsed damage line. `actor_name` is whatever the
/// client displayed (pilot name, NPC name, or ship type —
/// classification decides which, spec §0.1). Amounts are
/// tenths; `typed_tenths` is filled by
/// [`Encounter::resolve_types`] and stays untyped (all
/// zeroes, amount counted in `untyped`) when the weapon
/// cannot be resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DamageEvent {
    pub timestamp: Option<String>,
    pub unix_seconds: Option<i64>,
    /// Seconds from the encounter's first event (timeline x).
    pub second_offset: i64,
    pub direction: DamageDirection,
    pub amount_tenths: Tenths,
    pub actor_name: String,
    pub weapon_name: String,
    pub hit_quality: String,
}

/// Four-channel weapon damage weights (EM, Thermal,
/// Kinetic, Explosive) as integer dogma amounts scaled by
/// 1000, so fractional SDE values keep their ratio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WeaponRatios {
    pub em: i64,
    pub thermal: i64,
    pub kinetic: i64,
    pub explosive: i64,
}

impl WeaponRatios {
    pub fn total(&self) -> i128 {
        i128::from(self.em)
            + i128::from(self.thermal)
            + i128::from(self.kinetic)
            + i128::from(self.explosive)
    }

    pub fn is_resolved(&self) -> bool {
        self.total() > 0
    }

    /// Ratios from one catalogue row's charge damage
    /// attributes (dogma 114/118/117/116). `None` when the
    /// row carries no positive damage vector (R8: a turret
    /// module name alone never invents a damage split).
    pub fn from_fitting_type(row: &crate::names::fitting_types::FittingType) -> Option<Self> {
        let scale = |value: Option<f64>| -> i64 {
            value
                .filter(|v| v.is_finite() && *v > 0.0)
                .map(|v| (v * 1000.0).round() as i64)
                .unwrap_or(0)
        };
        let ratios = Self {
            em: scale(row.em_damage),
            thermal: scale(row.thermal_damage),
            kinetic: scale(row.kinetic_damage),
            explosive: scale(row.explosive_damage),
        };
        ratios.is_resolved().then_some(ratios)
    }
}

/// Split `amount_tenths` across the four damage types by
/// `ratios` with the largest-remainder method: floors first,
/// then the leftover tenths go one each to the largest
/// fractional remainders, ties in EM, Thermal, Kinetic,
/// Explosive order (spec R10 projection). The four outputs
/// always sum to `amount_tenths` exactly — including odd
/// tenths such as 1 tenth over an omni weapon, which lands
/// on EM by the documented tie order rather than vanishing.
/// Non-positive amounts or unresolved ratios yield zeroes
/// (the caller counts the amount as untyped instead).
pub fn allocate_typed_tenths(amount_tenths: Tenths, ratios: WeaponRatios) -> [Tenths; 4] {
    let total = ratios.total();
    if amount_tenths <= 0 || total <= 0 {
        return [0; 4];
    }
    let weights = [
        i128::from(ratios.em),
        i128::from(ratios.thermal),
        i128::from(ratios.kinetic),
        i128::from(ratios.explosive),
    ];
    let amount = i128::from(amount_tenths);
    let mut floors = [0i128; 4];
    let mut remainders = [0i128; 4];
    let mut assigned = 0i128;
    for i in 0..4 {
        let exact = amount * weights[i];
        floors[i] = exact / total;
        remainders[i] = exact % total;
        assigned += floors[i];
    }
    let mut leftover = amount - assigned;
    // Largest remainder first; the stable index order is
    // the EM/Thermal/Kinetic/Explosive tie-break.
    let mut order = [0usize, 1, 2, 3];
    order.sort_by(|a, b| remainders[*b].cmp(&remainders[*a]).then(a.cmp(b)));
    for index in order {
        if leftover <= 0 {
            break;
        }
        floors[index] += 1;
        leftover -= 1;
    }
    [
        floors[0] as Tenths,
        floors[1] as Tenths,
        floors[2] as Tenths,
        floors[3] as Tenths,
    ]
}

/// Normalized actor-name key: trim, collapse whitespace,
/// lowercase (the same normalization the fitting catalogue
/// uses, so log actors and SDE names compare identically).
pub fn normalize_actor_name(name: &str) -> String {
    normalize_type_name(name)
}

/// Strip EVE client markup (`<color=...>`, `<b>`, …) from a
/// gamelog body, leaving the displayed text. An unterminated
/// `<` drops the rest of the line rather than guessing.
fn strip_markup(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        if ch == '<' {
            for inner in chars.by_ref() {
                if inner == '>' {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Client hit-quality words that can occupy the last
/// segment of a canonical damage line. Exact
/// case-insensitive match only, so a real weapon named
/// with these words inside a longer name never matches.
fn is_hit_quality(word: &str) -> bool {
    matches!(
        word.trim().to_ascii_lowercase().as_str(),
        "hits"
            | "grazes"
            | "glances"
            | "glances off"
            | "penetrates"
            | "smashes"
            | "wrecks"
            | "misses"
            | "missed"
    )
}

/// Parse a gamelog timestamp (`2026.11.28 10:01:02`, EVE
/// time is UTC) to Unix seconds for segmentation.
pub fn parse_timestamp_seconds(timestamp: &str) -> Option<i64> {
    chrono::NaiveDateTime::parse_from_str(timestamp.trim(), "%Y.%m.%d %H:%M:%S")
        .ok()
        .map(|naive| naive.and_utc().timestamp())
}

/// Parse one combat body into a damage event. Supports the
/// canonical `<amount> (to|from) <actor> - <weapon> -
/// <quality>` shape (the Flutter parser's `_damageRegex`,
/// kept as the contract) with or without client markup, and
/// the daemon fixture shape `Your <weapon> hits <target>
/// for <amount>`. Misses and zero-amount lines return
/// `None`: only positive damage enters the accounting
/// (per-attacker spec R1). Logs counts only at the call
/// sites that aggregate; bodies are never logged.
pub fn parse_combat_body(body: &str, timestamp: Option<&str>) -> Option<DamageEvent> {
    let text = strip_markup(body);
    let unix_seconds = timestamp.and_then(parse_timestamp_seconds);
    let make = |direction, amount_hp: i64, actor: &str, weapon: &str, quality: &str| {
        if amount_hp <= 0 {
            return None;
        }
        let actor = actor.trim();
        if actor.is_empty() || actor.eq_ignore_ascii_case("unknown") {
            return None;
        }
        Some(DamageEvent {
            timestamp: timestamp.map(str::to_string),
            unix_seconds,
            second_offset: 0,
            direction,
            amount_tenths: hp_to_tenths(amount_hp),
            actor_name: actor.to_string(),
            weapon_name: weapon.trim().to_string(),
            hit_quality: quality.trim().to_string(),
        })
    };
    // Canonical: `123 from Artem S3 - Scourge Heavy Missile - Hits`
    if let Some((amount_raw, rest)) = text.split_once(' ') {
        if let Ok(amount_hp) = amount_raw.replace(',', "").parse::<i64>() {
            let direction = if let Some(tail) = rest.strip_prefix("from ") {
                Some((DamageDirection::Incoming, tail))
            } else {
                rest.strip_prefix("to ")
                    .map(|tail| (DamageDirection::Outgoing, tail))
            };
            if let Some((direction, tail)) = direction {
                // Three segments: actor - weapon - quality.
                // Two segments with a hit-quality word second
                // (`<amount> from <npc> - Hits`, common for
                // NPC lines with no weapon field): the quality
                // word is NOT a weapon name — storing it as
                // one would invent an unresolved "Hits"
                // weapon in the damage profile (#641 repair).
                let parts: Vec<&str> = tail.splitn(3, " - ").collect();
                match parts.len() {
                    3 => {
                        return make(direction, amount_hp, parts[0], parts[1], parts[2]);
                    }
                    2 if is_hit_quality(parts[1]) => {
                        return make(direction, amount_hp, parts[0], "", parts[1]);
                    }
                    2 => {
                        return make(direction, amount_hp, parts[0], parts[1], "");
                    }
                    _ => {}
                }
            }
        }
    }
    // Fixture/prose: `Your 200mm AutoCannon hits Target for 100`
    if let Some(rest) = text.strip_prefix("Your ") {
        if let Some((weapon, tail)) = rest.split_once(" hits ") {
            if let Some((target, amount_raw)) = tail.rsplit_once(" for ") {
                if let Ok(amount_hp) = amount_raw.replace(',', "").trim().parse::<i64>() {
                    return make(DamageDirection::Outgoing, amount_hp, target, weapon, "Hits");
                }
            }
        }
    }
    None
}

/// Parse one daemon log event; only `Combat` gamelog lines
/// can become damage events.
pub fn parse_log_event(event: &LogEvent) -> Option<DamageEvent> {
    if event.kind != LogEventKind::Combat {
        return None;
    }
    parse_combat_body(&event.body, event.timestamp.as_deref())
}

/// One segmented fight: damage events in time order with
/// per-second offsets from the first event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Encounter {
    pub events: Vec<DamageEvent>,
    /// Display stamp of the first event (log timestamp text).
    pub started_at: Option<String>,
}

impl Encounter {
    pub fn duration_seconds(&self) -> i64 {
        self.events.last().map(|e| e.second_offset).unwrap_or(0)
    }

    pub fn total_incoming_tenths(&self) -> Tenths {
        self.events
            .iter()
            .filter(|e| e.direction == DamageDirection::Incoming)
            .map(|e| e.amount_tenths)
            .sum()
    }

    pub fn total_outgoing_tenths(&self) -> Tenths {
        self.events
            .iter()
            .filter(|e| e.direction == DamageDirection::Outgoing)
            .map(|e| e.amount_tenths)
            .sum()
    }

    /// Stable content-derived persistence key for this
    /// encounter (`started|events|incoming|outgoing|
    /// duration`, display stamp or `untimed`). Captured
    /// at AI request time and carried with the result so
    /// persistence and display always target the fight
    /// the model actually saw, never whichever fight is
    /// selected when the result lands (#641 repair).
    /// Contains counts and the log's own timestamp text
    /// only — no character or type ids.
    pub fn stable_key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.started_at.as_deref().unwrap_or("untimed"),
            self.events.len(),
            self.total_incoming_tenths(),
            self.total_outgoing_tenths(),
            self.duration_seconds()
        )
    }

    /// Distinct incoming actors with summed damage, in
    /// first-appearance order (deterministic).
    pub fn incoming_actors(&self) -> Vec<CombatActor> {
        let mut actors: Vec<CombatActor> = Vec::new();
        for event in self
            .events
            .iter()
            .filter(|e| e.direction == DamageDirection::Incoming)
        {
            match actors
                .iter_mut()
                .find(|a| a.display_name == event.actor_name)
            {
                Some(actor) => {
                    actor.damage_tenths = actor.damage_tenths.saturating_add(event.amount_tenths);
                    if !event.weapon_name.is_empty()
                        && !actor.weapon_names.contains(&event.weapon_name)
                    {
                        actor.weapon_names.push(event.weapon_name.clone());
                    }
                    actor.last_second = event.second_offset;
                }
                None => actors.push(CombatActor {
                    display_name: event.actor_name.clone(),
                    actor_class: ActorClass::Player,
                    damage_tenths: event.amount_tenths,
                    weapon_names: if event.weapon_name.is_empty() {
                        Vec::new()
                    } else {
                        vec![event.weapon_name.clone()]
                    },
                    first_second: event.second_offset,
                    last_second: event.second_offset,
                }),
            }
        }
        actors
    }

    /// Typed + untyped incoming totals under `types`:
    /// `(typed [EM, Thermal, Kinetic, Explosive], untyped)`.
    /// `typed.sum() + untyped == total_incoming_tenths()`
    /// exactly, because every event allocates once here.
    pub fn incoming_typed_totals(
        &self,
        types: &FittingTypes,
    ) -> ([Tenths; 4], Tenths, Vec<String>) {
        let mut typed = [0 as Tenths; 4];
        let mut untyped: Tenths = 0;
        let mut unknown_weapons: Vec<String> = Vec::new();
        for event in self
            .events
            .iter()
            .filter(|e| e.direction == DamageDirection::Incoming)
        {
            match weapon_ratios(types, &event.weapon_name) {
                Some(ratios) => {
                    let split = allocate_typed_tenths(event.amount_tenths, ratios);
                    for i in 0..4 {
                        typed[i] = typed[i].saturating_add(split[i]);
                    }
                }
                None => {
                    untyped = untyped.saturating_add(event.amount_tenths);
                    if !event.weapon_name.is_empty()
                        && !unknown_weapons.contains(&event.weapon_name)
                    {
                        unknown_weapons.push(event.weapon_name.clone());
                    }
                }
            }
        }
        (typed, untyped, unknown_weapons)
    }
}

/// Resolve a logged weapon name to typed ratios by exact
/// normalized catalogue match (R8). Ambiguous or unknown
/// names resolve to nothing — never a guessed split.
pub fn weapon_ratios(types: &FittingTypes, weapon_name: &str) -> Option<WeaponRatios> {
    match types.lookup(weapon_name) {
        NameLookup::Found(row) => WeaponRatios::from_fitting_type(row),
        NameLookup::Unknown | NameLookup::Ambiguous => None,
    }
}

/// Group damage events into encounters: sorted by time, a
/// gap over [`ENCOUNTER_GAP_SECONDS`] starts a new fight.
/// Events without parseable timestamps keep input order at
/// the tail of the current encounter (never dropped).
pub fn segment_encounters(mut events: Vec<DamageEvent>) -> Vec<Encounter> {
    events.sort_by(|a, b| match (a.unix_seconds, b.unix_seconds) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    let mut encounters: Vec<Encounter> = Vec::new();
    let mut current: Vec<DamageEvent> = Vec::new();
    let mut last_seconds: Option<i64> = None;
    for event in events {
        if let (Some(now), Some(prev)) = (event.unix_seconds, last_seconds) {
            if now - prev > ENCOUNTER_GAP_SECONDS && !current.is_empty() {
                encounters.push(finish_encounter(std::mem::take(&mut current)));
            }
        }
        if event.unix_seconds.is_some() {
            last_seconds = event.unix_seconds;
        }
        current.push(event);
    }
    if !current.is_empty() {
        encounters.push(finish_encounter(current));
    }
    tracing::debug!(
        "[AAR] segmented encounters={} events={}",
        encounters.len(),
        encounters.iter().map(|e| e.events.len()).sum::<usize>()
    );
    encounters
}

fn finish_encounter(mut events: Vec<DamageEvent>) -> Encounter {
    let start = events.iter().filter_map(|e| e.unix_seconds).min();
    let mut fallback_second = 0i64;
    for event in &mut events {
        event.second_offset = match (event.unix_seconds, start) {
            (Some(now), Some(begin)) => now - begin,
            _ => {
                let offset = fallback_second;
                fallback_second += 1;
                offset
            }
        };
    }
    Encounter {
        started_at: events.first().and_then(|e| e.timestamp.clone()),
        events,
    }
}

/// What a log actor name most likely denotes (spec §2.1).
/// Classification runs before any correlation; `Npc` actors
/// never correlate to player attackers (R2.1.2) and
/// `ShipType` actors cap at `Probable` (R2.1.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActorClass {
    Player,
    Npc,
    ShipType,
    Ambiguous,
}

impl ActorClass {
    pub fn label(&self) -> &'static str {
        match self {
            ActorClass::Player => "Player",
            ActorClass::Npc => "NPC",
            ActorClass::ShipType => "Ship type",
            ActorClass::Ambiguous => "Ambiguous",
        }
    }
}

/// One distinct incoming log actor with its damage total.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CombatActor {
    pub display_name: String,
    pub actor_class: ActorClass,
    pub damage_tenths: Tenths,
    pub weapon_names: Vec<String>,
    pub first_second: i64,
    pub last_second: i64,
}

/// Pre-resolved name knowledge for classification: exact
/// normalized ship-type names and NPC display names. Built
/// by the caller from bundled catalogues so this module
/// stays pure and testable without file I/O.
#[derive(Debug, Clone, Default)]
pub struct TypeKnowledge {
    pub ship_type_names: HashSet<String>,
    pub npc_names: HashSet<String>,
}

impl TypeKnowledge {
    /// Ship names from the bundled fitting catalogue
    /// (category 6 hulls). NPC display names are not in
    /// that extract, so NPC classification additionally
    /// uses the killmail side: an actor matching no player
    /// attacker and no ship type stays `Player` by default
    /// (spec §2.1 table) unless the caller seeds `npc_names`
    /// from a richer source. Never invents NPC identities.
    pub fn from_fitting_types(types: &FittingTypes) -> Self {
        let ship_type_names = types
            .types
            .iter()
            .filter(|row| row.category_id == 6)
            .map(|row| normalize_actor_name(&row.name))
            .collect();
        tracing::debug!("[AAR] type knowledge built from fitting catalogue");
        Self {
            ship_type_names,
            npc_names: HashSet::new(),
        }
    }
}

/// Classify one log actor (spec §2.1). Exact normalized
/// matches only — `Sabre` never matches `Sabre Fleet
/// Issue` by substring (T1.6).
pub fn classify_actor(
    display_name: &str,
    attacker_names_normalized: &HashSet<String>,
    knowledge: &TypeKnowledge,
    fight_has_player_attackers: bool,
) -> ActorClass {
    let key = normalize_actor_name(display_name);
    let matches_attacker = attacker_names_normalized.contains(&key);
    let is_npc = knowledge.npc_names.contains(&key);
    let is_ship = knowledge.ship_type_names.contains(&key);
    if matches_attacker && (is_npc || is_ship) {
        ActorClass::Ambiguous
    } else if matches_attacker {
        ActorClass::Player
    } else if is_npc {
        ActorClass::Npc
    } else if is_ship && fight_has_player_attackers {
        ActorClass::ShipType
    } else if is_ship {
        // No player attackers on the killmail: a hull name
        // in the log is most plausibly an NPC hull display.
        ActorClass::Npc
    } else {
        ActorClass::Player
    }
}

/// One killmail attacker as correlation input. All display
/// fields are resolved names (never raw ids in UI/logs);
/// `sort_key` is an opaque deterministic tie-break token
/// supplied by the caller (R2.5.3) and is never rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KillmailAttackerInput {
    pub character_name: Option<String>,
    pub ship_name: Option<String>,
    pub weapon_name: Option<String>,
    pub damage_done_tenths: Tenths,
    pub final_blow: bool,
    pub is_player: bool,
    pub sort_key: i64,
}

/// Correlation confidence band (spec §2.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorrelationConfidence {
    Confirmed,
    Probable,
    Possible,
}

impl CorrelationConfidence {
    pub fn label(&self) -> &'static str {
        match self {
            CorrelationConfidence::Confirmed => "Confirmed",
            CorrelationConfidence::Probable => "Probable",
            CorrelationConfidence::Possible => "Possible",
        }
    }

    fn from_score(score_milli: i32) -> Option<Self> {
        if score_milli >= CONFIRMED_FLOOR {
            Some(CorrelationConfidence::Confirmed)
        } else if score_milli >= PROBABLE_FLOOR {
            Some(CorrelationConfidence::Probable)
        } else if score_milli >= POSSIBLE_FLOOR {
            Some(CorrelationConfidence::Possible)
        } else {
            None
        }
    }
}

/// Why an actor or attacker stayed uncorrelated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UncorrelatedReason {
    BelowThreshold,
    Ambiguous,
    NpcActor,
    NoLogPresence,
}

impl UncorrelatedReason {
    pub fn label(&self) -> &'static str {
        match self {
            UncorrelatedReason::BelowThreshold => "Below correlation threshold",
            UncorrelatedReason::Ambiguous => "Ambiguous match",
            UncorrelatedReason::NpcActor => "NPC damage",
            UncorrelatedReason::NoLogPresence => "Not present in combat log",
        }
    }
}

/// One assigned (actor, attacker) pair with its inspectable
/// basis: every signal that fired, by name (R3.1.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorrelatedAttacker {
    pub actor_name: String,
    pub character_name: Option<String>,
    pub ship_name: Option<String>,
    pub confidence: CorrelationConfidence,
    pub score_milli: i32,
    pub signals: Vec<&'static str>,
    pub damage_tenths: Tenths,
}

/// Full correlation result. The three damage totals plus
/// correlated damage equal total incoming exactly (R2.6.4):
/// `correlated + unattributed + npc == total`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CorrelationOutcome {
    pub correlated: Vec<CorrelatedAttacker>,
    pub unattributed_actors: Vec<CombatActor>,
    pub uncorrelated_attackers: Vec<KillmailAttackerInput>,
    pub correlated_tenths: Tenths,
    pub unattributed_tenths: Tenths,
    pub npc_tenths: Tenths,
    /// Whether any NPC name knowledge existed when this
    /// outcome was computed (seeded names or a killmail
    /// NPC participant). When false, `npc_tenths` is
    /// always 0 and NPC damage sits in Unattributed —
    /// callers must present the player/NPC split as
    /// unavailable rather than as a measured zero
    /// (#641 repair). Conservation holds either way.
    pub npc_classification_available: bool,
    pub total_incoming_tenths: Tenths,
    /// Per unattributed actor display name, why.
    pub reasons: HashMap<String, UncorrelatedReason>,
}

impl CorrelationOutcome {
    /// The exact conservation identity (R2.6.4 / AC3.1).
    pub fn conserves(&self) -> bool {
        self.correlated_tenths + self.unattributed_tenths + self.npc_tenths
            == self.total_incoming_tenths
    }
}

struct ScoredPair {
    actor_index: usize,
    attacker_index: usize,
    score: i32,
    signals: Vec<&'static str>,
    has_name: bool,
}

fn damage_signal_weight(actor_damage: Tenths, attacker_damage: Tenths) -> i32 {
    if actor_damage <= 0 || attacker_damage <= 0 {
        return 0;
    }
    let lo = i128::from(actor_damage.min(attacker_damage));
    let hi = i128::from(actor_damage.max(attacker_damage));
    let ratio_percent = (lo * 100) / hi;
    if ratio_percent >= i128::from(DAMAGE_RATIO_FULL_PERCENT) {
        W_DAMAGE
    } else if ratio_percent >= i128::from(DAMAGE_RATIO_HALF_PERCENT) {
        W_DAMAGE_HALF
    } else {
        0
    }
}

/// Correlate log actors to killmail attackers (spec §2).
/// Pure and deterministic: same inputs, same assignment,
/// every run (AC1.7). `actors` are classified in place by
/// the caller-visible copy in the outcome; NPC damage is
/// bucketed before any scoring so it can never bind to a
/// player attacker (R2.1.2). No network, no I/O (R5.3).
pub fn correlate(
    encounter: &Encounter,
    attackers: &[KillmailAttackerInput],
    knowledge: &TypeKnowledge,
) -> CorrelationOutcome {
    let total = encounter.total_incoming_tenths();
    let mut actors = encounter.incoming_actors();
    let attacker_names: HashSet<String> = attackers
        .iter()
        .filter(|a| a.is_player)
        .filter_map(|a| a.character_name.as_deref())
        .map(normalize_actor_name)
        .collect();
    // NPC killmail participants prove their display names
    // are NPCs (the killmail lists them without a pilot):
    // fold those names into the classification knowledge
    // so their damage buckets as NPC even when the bundled
    // catalogue carries no NPC name table.
    let mut effective_knowledge = knowledge.clone();
    for attacker in attackers.iter().filter(|a| !a.is_player) {
        if let Some(name) = attacker
            .character_name
            .as_deref()
            .or(attacker.ship_name.as_deref())
        {
            effective_knowledge
                .npc_names
                .insert(normalize_actor_name(name));
        }
    }
    let has_player_attackers = attackers.iter().any(|a| a.is_player);
    for actor in &mut actors {
        actor.actor_class = classify_actor(
            &actor.display_name,
            &attacker_names,
            &effective_knowledge,
            has_player_attackers,
        );
    }
    // Last incoming actor (for the final-blow signal).
    let last_actor_name = encounter
        .events
        .iter()
        .rev()
        .find(|e| e.direction == DamageDirection::Incoming)
        .map(|e| e.actor_name.clone());
    let player_actor_count = actors
        .iter()
        .filter(|a| matches!(a.actor_class, ActorClass::Player | ActorClass::Ambiguous))
        .count();
    let player_attacker_count = attackers.iter().filter(|a| a.is_player).count();
    let npc_attacker_present = attackers.iter().any(|a| !a.is_player);

    let mut pairs: Vec<ScoredPair> = Vec::new();
    for (actor_index, actor) in actors.iter().enumerate() {
        if actor.actor_class == ActorClass::Npc {
            continue;
        }
        let actor_key = normalize_actor_name(&actor.display_name);
        for (attacker_index, attacker) in attackers.iter().enumerate() {
            if !attacker.is_player {
                continue;
            }
            let mut score = 0i32;
            let mut signals: Vec<&'static str> = Vec::new();
            let has_name = attacker
                .character_name
                .as_deref()
                .map(normalize_actor_name)
                .is_some_and(|name| name == actor_key);
            if has_name {
                score += W_NAME;
                signals.push("name match");
            }
            if attacker
                .ship_name
                .as_deref()
                .map(normalize_actor_name)
                .is_some_and(|ship| ship == actor_key)
            {
                score += W_SHIP;
                signals.push("ship type match");
            }
            if let Some(weapon) = attacker.weapon_name.as_deref() {
                let weapon_key = normalize_actor_name(weapon);
                if actor
                    .weapon_names
                    .iter()
                    .any(|w| normalize_actor_name(w) == weapon_key)
                {
                    score += W_WEAPON;
                    signals.push("weapon match");
                }
            }
            let damage_weight =
                damage_signal_weight(actor.damage_tenths, attacker.damage_done_tenths);
            if damage_weight > 0 {
                score += damage_weight;
                signals.push("damage proportion");
            }
            if attacker.final_blow
                && last_actor_name.as_deref() == Some(actor.display_name.as_str())
            {
                score += W_TIME;
                signals.push("final blow timing");
            }
            let sole_applies = player_attacker_count == 1
                && player_actor_count == 1
                && matches!(
                    actor.actor_class,
                    ActorClass::Player | ActorClass::Ambiguous
                )
                && !(npc_attacker_present
                    && !matches!(
                        actor.actor_class,
                        ActorClass::Player | ActorClass::Ambiguous
                    ));
            if sole_applies {
                score += W_SOLE;
                signals.push("sole attacker");
            }
            // R2.2.2: damage proportion alone never correlates.
            let non_damage = score - damage_weight;
            if non_damage <= 0 {
                continue;
            }
            // Scores clamp at 1.00 (design check table).
            // The ship-type Probable cap (R2.1.3) applies to
            // the confidence band at assignment, not the
            // score, so the inspectable basis stays honest.
            score = score.min(1000);
            if score >= POSSIBLE_FLOOR {
                pairs.push(ScoredPair {
                    actor_index,
                    attacker_index,
                    score,
                    signals,
                    has_name,
                });
            }
        }
    }

    // Greedy one-to-one assignment with ambiguity judged
    // at pick time (R2.5.2 + design T3.2): fix the top
    // remaining pair first; if a competing remaining pair
    // shares its actor or attacker within the margin,
    // neither is assigned and the actor drops to
    // unattributed as ambiguous. A higher pair claiming
    // the shared side first therefore resolves what would
    // otherwise look like a tie. An exact name match is
    // decisive: name-vs-no-name at equal score is not a tie.
    let mut ambiguous_actors: HashSet<usize> = HashSet::new();
    let mut used_actors: HashSet<usize> = HashSet::new();
    let mut used_attackers: HashSet<usize> = HashSet::new();
    let mut correlated: Vec<CorrelatedAttacker> = Vec::new();
    let mut correlated_tenths: Tenths = 0;
    let pair_order = |a: &ScoredPair, b: &ScoredPair| {
        b.score
            .cmp(&a.score)
            .then(
                attackers[b.attacker_index]
                    .damage_done_tenths
                    .cmp(&attackers[a.attacker_index].damage_done_tenths),
            )
            .then(
                attackers[a.attacker_index]
                    .sort_key
                    .cmp(&attackers[b.attacker_index].sort_key),
            )
            .then(
                actors[a.actor_index]
                    .display_name
                    .cmp(&actors[b.actor_index].display_name),
            )
    };
    loop {
        pairs.sort_by(&pair_order);
        let Some(top) = pairs.first() else { break };
        let (top_actor, top_attacker, top_score, top_name) =
            (top.actor_index, top.attacker_index, top.score, top.has_name);
        // R2.5.2 (#641 repair): EVERY pair inside the
        // margin that shares the top pair's actor OR
        // attacker is contested, and ALL actors in the
        // contested set drop to Unattributed(Ambiguous) —
        // on both sides. Dropping only the top actor (the
        // old behaviour) left the competing actor's pair
        // in the pool to win the same attacker next pass,
        // counting tied damage as correlated.
        let mut drop_actors: HashSet<usize> = pairs
            .iter()
            .skip(1)
            .filter(|other| {
                (other.actor_index == top_actor || other.attacker_index == top_attacker)
                    && top_score - other.score <= AMBIGUITY_MARGIN
                    && !(top_name && !other.has_name)
            })
            .map(|other| other.actor_index)
            .collect();
        if !drop_actors.is_empty() {
            drop_actors.insert(top_actor);
            ambiguous_actors.extend(drop_actors.iter().copied());
            pairs.retain(|pair| !drop_actors.contains(&pair.actor_index));
            continue;
        }
        let pair = pairs.remove(0);
        pairs.retain(|other| {
            other.actor_index != pair.actor_index && other.attacker_index != pair.attacker_index
        });
        let Some(mut confidence) = CorrelationConfidence::from_score(pair.score) else {
            continue;
        };
        // R2.1.3: a ship-type name identifies a hull, not
        // a pilot — cap the band at Probable.
        if actors[pair.actor_index].actor_class == ActorClass::ShipType
            && confidence == CorrelationConfidence::Confirmed
        {
            confidence = CorrelationConfidence::Probable;
        }
        used_actors.insert(pair.actor_index);
        used_attackers.insert(pair.attacker_index);
        let actor = &actors[pair.actor_index];
        let attacker = &attackers[pair.attacker_index];
        correlated_tenths = correlated_tenths.saturating_add(actor.damage_tenths);
        correlated.push(CorrelatedAttacker {
            actor_name: actor.display_name.clone(),
            character_name: attacker.character_name.clone(),
            ship_name: attacker.ship_name.clone(),
            confidence,
            score_milli: pair.score,
            signals: pair.signals.clone(),
            damage_tenths: actor.damage_tenths,
        });
    }
    // Present correlated attackers by damage, name tie-break.
    correlated.sort_by(|a, b| {
        b.damage_tenths
            .cmp(&a.damage_tenths)
            .then(a.actor_name.cmp(&b.actor_name))
    });

    let mut outcome = CorrelationOutcome {
        correlated,
        correlated_tenths,
        npc_classification_available: !effective_knowledge.npc_names.is_empty(),
        total_incoming_tenths: total,
        ..CorrelationOutcome::default()
    };
    for (index, actor) in actors.iter().enumerate() {
        if used_actors.contains(&index) {
            continue;
        }
        let reason = if actor.actor_class == ActorClass::Npc {
            outcome.npc_tenths = outcome.npc_tenths.saturating_add(actor.damage_tenths);
            UncorrelatedReason::NpcActor
        } else if ambiguous_actors.contains(&index) {
            outcome.unattributed_tenths = outcome
                .unattributed_tenths
                .saturating_add(actor.damage_tenths);
            UncorrelatedReason::Ambiguous
        } else {
            outcome.unattributed_tenths = outcome
                .unattributed_tenths
                .saturating_add(actor.damage_tenths);
            UncorrelatedReason::BelowThreshold
        };
        outcome.reasons.insert(actor.display_name.clone(), reason);
        outcome.unattributed_actors.push(actor.clone());
    }
    for (index, attacker) in attackers.iter().enumerate() {
        if !used_attackers.contains(&index) {
            outcome.uncorrelated_attackers.push(attacker.clone());
        }
    }
    tracing::info!(
        "[AAR] correlation correlated={} unattributed_actors={} uncorrelated_attackers={} conserves={}",
        outcome.correlated.len(),
        outcome.unattributed_actors.len(),
        outcome.uncorrelated_attackers.len(),
        outcome.conserves()
    );
    for hit in &outcome.correlated {
        tracing::debug!(
            "[AAR] correlated actor name={} confidence={} score_milli={} signals={}",
            hit.actor_name,
            hit.confidence.label(),
            hit.score_milli,
            hit.signals.join(", ")
        );
    }
    outcome
}

/// Fights in one listener's combat log, newest first, as `(first second,
/// last second, damage lines)`. Lines without a readable time are left
/// out. Activity runs (#701) offer the newest as a Combat/DED or Abyssal
/// run's times; nothing is assigned from it.
pub fn encounter_spans(events: &[LogEvent], listener: &str) -> Vec<(i64, i64, usize)> {
    let damage: Vec<DamageEvent> = events
        .iter()
        .filter(|e| e.listener.as_deref() == Some(listener))
        .filter_map(parse_log_event)
        .filter(|d| d.unix_seconds.is_some())
        .collect();
    let mut spans: Vec<(i64, i64, usize)> = segment_encounters(damage)
        .into_iter()
        .filter_map(|fight| {
            let mut seconds = fight.events.iter().filter_map(|e| e.unix_seconds);
            let first = seconds.next()?;
            let (low, high) = seconds.fold((first, first), |(l, h), s| (l.min(s), h.max(s)));
            Some((low, high, fight.events.len()))
        })
        .collect();
    spans.reverse();
    tracing::debug!(
        fights = spans.len(),
        "[AAR] combat spans offered as run times"
    );
    spans
}

#[cfg(test)]
mod activity_returns_tests {
    use super::*;
    use crate::daemon::LogSource;

    fn hit(ts: &str, listener: &str) -> LogEvent {
        LogEvent {
            source: LogSource::GameLog,
            kind: LogEventKind::Combat,
            timestamp: Some(ts.into()),
            listener: Some(listener.into()),
            channel: None,
            speaker: None,
            body: "120 to Pithi Arrogator - Light Missile - Hits".into(),
        }
    }

    #[test]
    fn activity_returns_encounter_spans_stay_with_the_listener_newest_first() {
        let events = [
            hit("2026.11.28 10:00:00", "Aria Voss"),
            hit("2026.11.28 10:00:40", "Aria Voss"),
            hit("2026.11.28 10:00:20", "Marcus Hale"),
            hit("2026.11.28 10:05:00", "Aria Voss"),
            LogEvent {
                timestamp: Some("not a time".into()),
                ..hit("", "Aria Voss")
            },
        ];
        let at = |ts| parse_timestamp_seconds(ts).unwrap();
        assert_eq!(
            encounter_spans(&events, "Aria Voss"),
            vec![
                (at("2026.11.28 10:05:00"), at("2026.11.28 10:05:00"), 1),
                (at("2026.11.28 10:00:00"), at("2026.11.28 10:00:40"), 2),
            ]
        );
        assert_eq!(encounter_spans(&events, "Marcus Hale").len(), 1);
        assert!(encounter_spans(&events, "Nobody").is_empty());
    }
}
