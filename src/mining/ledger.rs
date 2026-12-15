//! Pure mining ledger math: session yield/residue totals, compressed
//! conversions, hub valuation, and ore-hold countdowns.
//! No egui, network, or database work happens here.
//!
//! Since *Catalyst* one mining cycle can log three lines: the base yield,
//! a critical success that adds bonus ore on top of it, and ore lost as
//! residue. The bonus is counted in the mined total and also kept apart,
//! and residue is never counted as mined ore (#701).

use crate::daemon::{LogEvent, LogEventKind};
use crate::fitting::dogma_catalogue::DogmaCatalogue;

/// SDE dogma attribute for a dedicated mining hold.
pub const MINING_HOLD_ATTRIBUTE_ID: i64 = 1556;
/// SDE dogma attribute for a specialized ore hold.
pub const SPECIALIZED_ORE_HOLD_ATTRIBUTE_ID: i64 = 3272;

/// One observed mining yield sample. Names are resolved display names,
/// never raw type ids.
#[derive(Debug, Clone, PartialEq)]
pub struct MiningSample {
    pub ore_name: String,
    /// Everything mined, critical bonus included.
    pub yield_m3: f64,
    pub residue_m3: f64,
    /// The part of `yield_m3` that a critical success added.
    pub critical_m3: f64,
}

/// Aggregated yield and residue for a session or fleet.
#[derive(Debug, Clone, PartialEq)]
pub struct OreTotal {
    pub ore_name: String,
    pub yield_m3: f64,
    pub residue_m3: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionTotals {
    /// Everything mined, critical bonus included: what fills the hold.
    pub yield_m3: f64,
    pub residue_m3: f64,
    pub samples: usize,
    pub by_ore: Vec<OreTotal>,
    pub skipped_unknown_ore: usize,
    /// Bonus ore from critical successes, already inside `yield_m3`.
    pub critical_m3: f64,
    pub criticals: usize,
    /// Residue units with no measured ore to charge them to: logged before
    /// any ore line, or after a cycle of an ore whose volume is unknown.
    pub unplaced_residue_units: i64,
    /// Units mined of ores whose volume is unknown, kept out of every m3.
    pub unknown_ore_units: i64,
    /// Lines in a known mining form whose figures could not be read.
    pub malformed_lines: usize,
}

impl SessionTotals {
    pub fn total_m3(&self) -> f64 {
        self.yield_m3.max(0.0) + self.residue_m3.max(0.0)
    }
    pub fn residue_ratio(&self) -> f64 {
        residue_ratio(self.yield_m3, self.residue_m3)
    }
    /// Ore from ordinary cycles, without critical bonus.
    pub fn base_m3(&self) -> f64 {
        (self.yield_m3.max(0.0) - self.critical_m3.max(0.0)).max(0.0)
    }
}

/// Which part of a mining cycle one gamelog line reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CyclePart {
    Base,
    Critical,
    Residue,
}

impl CyclePart {
    pub fn key(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Critical => "critical",
            Self::Residue => "residue",
        }
    }

    pub fn parse(key: &str) -> Option<Self> {
        [Self::Base, Self::Critical, Self::Residue]
            .into_iter()
            .find(|part| part.key() == key)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Base => "Base yield",
            Self::Critical => "Critical bonus",
            Self::Residue => "Residue",
        }
    }
}

/// One part of a mining gamelog line. `ore` is `None` on the residue line,
/// which names no ore: it belongs to the cycle logged just before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MiningLine {
    pub part: CyclePart,
    pub units: i64,
    pub ore: Option<String>,
}

/// The largest unit count one line may carry. Anything larger is not a
/// mining cycle and is ignored rather than allowed to overflow totals.
pub const MAX_LINE_UNITS: i64 = 1_000_000_000;

/// Remove EVE client markup such as `<color=0x77ffffff>` and
/// `<font size=10>` so the digits inside tags are never read as figures.
pub fn strip_markup(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut in_tag = false;
    for c in body.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whole units such as `1,071`. Decimals, signs, misplaced thousands
/// separators and values past [`MAX_LINE_UNITS`] are refused.
fn whole_units(text: &str) -> Option<i64> {
    let mut groups = text.split(',');
    let first = groups.next()?;
    let grouped = text.contains(',');
    if first.is_empty() || (grouped && first.len() > 3) || groups.any(|g| g.len() != 3) {
        return None;
    }
    let digits = text.replace(',', "");
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits
        .parse::<i64>()
        .ok()
        .filter(|units| (1..=MAX_LINE_UNITS).contains(units))
}

fn ore_name(text: &str) -> Option<String> {
    let name = text.trim().trim_end_matches(['.', '!']).trim();
    (!name.is_empty() && name.chars().any(char::is_alphabetic)).then(|| name.to_string())
}

/// Parse one `(mining)` gamelog body into the parts it reports. The forms
/// are `You mined N units of X`, which older clients follow with
/// `with a lost residue of M units`, `Critical mining success! You mined an
/// additional N units of X`, and `Additional N units depleted from asteroid
/// as residue`. Markup is removed first. Anything else yields nothing.
pub fn parse_mining_lines(body: &str) -> Vec<MiningLine> {
    let text = strip_markup(body);
    let lower = text.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("critical mining success! you mined an additional ")
        .map(|_| &text["Critical mining success! You mined an additional ".len()..])
    {
        let Some((units, ore)) = rest.split_once(" units of ") else {
            return Vec::new();
        };
        return match (whole_units(units), ore_name(ore)) {
            (Some(units), Some(ore)) => vec![MiningLine {
                part: CyclePart::Critical,
                units,
                ore: Some(ore),
            }],
            _ => Vec::new(),
        };
    }
    if let Some(rest) = lower
        .strip_prefix("additional ")
        .filter(|rest| rest.ends_with(" units depleted from asteroid as residue"))
    {
        let units = &rest[..rest.len() - " units depleted from asteroid as residue".len()];
        return whole_units(units)
            .map(|units| MiningLine {
                part: CyclePart::Residue,
                units,
                ore: None,
            })
            .into_iter()
            .collect();
    }
    let Some(rest) = lower
        .strip_prefix("you mined ")
        .map(|_| &text["You mined ".len()..])
    else {
        return Vec::new();
    };
    let Some((units, tail)) = rest.split_once(" units of ") else {
        return Vec::new();
    };
    let (ore, residue) = match tail.split_once(" with a lost residue of ") {
        // A residue figure that cannot be read refuses the whole line.
        Some((ore, lost)) => match lost.strip_suffix(" units").and_then(whole_units) {
            Some(lost) => (ore, Some(lost)),
            None => return Vec::new(),
        },
        None => (tail, None),
    };
    let (Some(units), Some(ore)) = (whole_units(units), ore_name(ore)) else {
        return Vec::new();
    };
    let mut lines = vec![MiningLine {
        part: CyclePart::Base,
        units,
        ore: Some(ore.clone()),
    }];
    if let Some(lost) = residue {
        lines.push(MiningLine {
            part: CyclePart::Residue,
            units: lost,
            ore: Some(ore),
        });
    }
    lines
}

/// A body in one of the client's own mining forms whose figures cannot be
/// read (a sign, a fraction, an oversized count, a bad thousands group).
/// It is refused whole: never handed to the looser older-format reading,
/// which would find some other number in it.
pub fn malformed_mining_line(body: &str) -> bool {
    let lower = strip_markup(body).to_ascii_lowercase();
    let recognized = lower.starts_with("you mined ")
        || lower.starts_with("critical mining success!")
        || (lower.starts_with("additional ") && lower.ends_with(" as residue"));
    recognized && parse_mining_lines(body).is_empty()
}

/// Ore grades as Catalyst-era clients name them ("Veldspar II-Grade").
const ORE_GRADES: [&str; 5] = ["I-Grade", "II-Grade", "III-Grade", "IV-Grade", "V-Grade"];

/// The ore a grade name belongs to: `Veldspar II-Grade` is `Veldspar`.
pub fn ore_grade_base(name: &str) -> Option<&str> {
    let (base, grade) = name.trim().rsplit_once(' ')?;
    (ORE_GRADES.contains(&grade) && !base.trim().is_empty()).then(|| base.trim())
}

/// Cubic metres per unit of a logged ore, from the bundled catalogue only.
/// The exact name first, then the type the pilot's resolved names give it,
/// then, for a grade the catalogue does not name, its base ore: every grade
/// of an ore shares the base ore's volume in the bundled catalogue. `None`
/// when none of these is a catalogue row with a positive volume.
pub fn catalogue_ore_volume(
    types: &crate::names::FittingTypes,
    resolved: Option<i64>,
    name: &str,
) -> Option<f64> {
    use crate::names::NameLookup;
    let positive = |v: Option<f64>| v.filter(|v| v.is_finite() && *v > 0.0);
    if let NameLookup::Found(row) = types.lookup_quiet(name) {
        return positive(row.volume);
    }
    if let Some(row) = resolved.and_then(|id| types.lookup_by_id(id)) {
        return positive(row.volume);
    }
    match types.lookup_quiet(ore_grade_base(name)?) {
        NameLookup::Found(row) if row.category_id == ASTEROID_CATEGORY => positive(row.volume),
        _ => None,
    }
}

/// The asteroid category in the bundled catalogue.
const ASTEROID_CATEGORY: i64 = 25;

/// Base yield, critical bonus and residue kept apart, in units and, where
/// the ore's volume is known, cubic metres.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CatalystSplit {
    pub base_units: i64,
    pub critical_units: i64,
    pub residue_units: i64,
    pub base_m3: f64,
    pub critical_m3: f64,
    pub residue_m3: f64,
    /// Base cycles and critical successes seen.
    pub cycles: usize,
    pub criticals: usize,
    /// Units whose ore volume is unknown, so their m³ is not counted.
    pub unmeasured_units: i64,
}

impl CatalystSplit {
    /// The share of mined ore that critical successes added, by volume.
    pub fn critical_share(&self) -> Option<f64> {
        let mined = self.base_m3 + self.critical_m3;
        (mined > 0.0).then(|| self.critical_m3 / mined)
    }

    pub fn add(&mut self, line: &MiningLine, volume_per_unit: Option<f64>) {
        let volume = volume_per_unit.filter(|v| v.is_finite() && *v > 0.0);
        let m3 = volume.map(|v| line.units as f64 * v);
        if m3.is_none() {
            self.unmeasured_units = self.unmeasured_units.saturating_add(line.units);
        }
        let (units, total) = match line.part {
            CyclePart::Base => {
                self.cycles += 1;
                (&mut self.base_units, &mut self.base_m3)
            }
            CyclePart::Critical => {
                self.criticals += 1;
                (&mut self.critical_units, &mut self.critical_m3)
            }
            CyclePart::Residue => (&mut self.residue_units, &mut self.residue_m3),
        };
        *units = units.saturating_add(line.units);
        *total += m3.unwrap_or(0.0);
    }
}

/// Split mining lines in log order. A residue line that names no ore takes
/// the ore of the cycle logged before it.
pub fn catalyst_split<'a>(
    lines: impl IntoIterator<Item = &'a MiningLine>,
    volume_of: &dyn Fn(&str) -> Option<f64>,
) -> CatalystSplit {
    let mut split = CatalystSplit::default();
    let mut last: Option<&str> = None;
    for line in lines {
        let ore = line.ore.as_deref().or(last);
        if line.part != CyclePart::Residue {
            last = line.ore.as_deref();
        }
        split.add(line, ore.and_then(volume_of));
    }
    split
}

/// Exact residue share: `residue / max(yield + residue, 1e-9)`.
pub fn residue_ratio(yield_m3: f64, residue_m3: f64) -> f64 {
    let y = yield_m3.max(0.0);
    let r = residue_m3.max(0.0);
    r / (y + r).max(1e-9)
}

/// Rolling rate in cubic metres per hour; zero without elapsed time.
pub fn m3_per_hour(total_m3: f64, elapsed_secs: f64) -> f64 {
    if elapsed_secs <= 0.0 || total_m3 <= 0.0 {
        return 0.0;
    }
    total_m3 / elapsed_secs * 3600.0
}

/// ISK per hour for a valued total; zero without elapsed time.
pub fn isk_per_hour(total_isk: f64, elapsed_secs: f64) -> f64 {
    if elapsed_secs <= 0.0 || total_isk <= 0.0 {
        return 0.0;
    }
    total_isk / elapsed_secs * 3600.0
}

/// Price per cubic metre for a raw ore type from its per-unit hub
/// price and SDE volume per unit (`price_per_unit / volume`).
pub fn price_per_m3_from_unit(price_per_unit: f64, volume_per_unit: f64) -> Option<f64> {
    if price_per_unit > 0.0 && volume_per_unit > 0.0 {
        Some(price_per_unit / volume_per_unit)
    } else {
        None
    }
}

/// Price per cubic metre of raw-equivalent ore for a compressed type.
/// One compressed batch represents `portion_size` raw units (SDE
/// `portionSize`, 100 -> 1), so the denominator is
/// `portion_size * raw_volume_per_unit`.
pub fn compressed_price_per_m3(
    compressed_price_per_unit: f64,
    raw_volume_per_unit: f64,
    portion_size: i64,
) -> Option<f64> {
    let portion = compressed_portion_size(portion_size) as f64;
    if compressed_price_per_unit > 0.0 && raw_volume_per_unit > 0.0 {
        Some(compressed_price_per_unit / (portion * raw_volume_per_unit))
    } else {
        None
    }
}

/// Honest session valuation: priced and unpriced yield stay separate.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionValuation {
    pub priced_isk: f64,
    pub priced_yield_m3: f64,
    pub unpriced_yield_m3: f64,
}

impl SessionValuation {
    pub fn all_priced(&self) -> bool {
        self.unpriced_yield_m3 <= 0.0 && self.priced_yield_m3 > 0.0
    }
    pub fn isk_per_hour(&self, elapsed_secs: f64) -> Option<f64> {
        if elapsed_secs > 0.0 && self.priced_isk > 0.0 {
            Some(isk_per_hour(self.priced_isk, elapsed_secs))
        } else {
            None
        }
    }
}

/// Value per-ore yield at per-m3 prices keyed by ore name. Ores without
/// a cached quote contribute to `unpriced_yield_m3`, never to ISK.
pub fn value_session_by_ore(
    totals: &SessionTotals,
    price_per_m3_by_ore: &std::collections::HashMap<String, f64>,
) -> SessionValuation {
    let mut out = SessionValuation {
        priced_isk: 0.0,
        priced_yield_m3: 0.0,
        unpriced_yield_m3: 0.0,
    };
    if totals.by_ore.is_empty() {
        out.unpriced_yield_m3 = totals.yield_m3.max(0.0);
        return out;
    }
    for ore in &totals.by_ore {
        match price_per_m3_by_ore.get(&ore.ore_name).filter(|p| **p > 0.0) {
            Some(price) => {
                out.priced_isk += ore.yield_m3.max(0.0) * price;
                out.priced_yield_m3 += ore.yield_m3.max(0.0);
            }
            None => out.unpriced_yield_m3 += ore.yield_m3.max(0.0),
        }
    }
    tracing::debug!(
        "[MINING] session valuation priced_m3={:.1} unpriced_m3={:.1}",
        out.priced_yield_m3,
        out.unpriced_yield_m3
    );
    out
}

/// Parse an EVE gamelog timestamp (`2026.11.28 10:01:02`) to Unix secs.
pub fn parse_log_timestamp_to_unix(ts: &str) -> Option<i64> {
    let trimmed = ts.trim();
    for fmt in ["%Y.%m.%d %H:%M:%S", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(dt.and_utc().timestamp());
        }
    }
    chrono::DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.timestamp())
}

/// Measured elapsed seconds between first and last mining events for
/// one listener, falling back to a stamped session start -> last event.
/// `None` when no usable interval exists (rate not observed yet).
pub fn session_elapsed_secs(
    events: &[LogEvent],
    listener: Option<&str>,
    session_started_unix: Option<i64>,
) -> Option<f64> {
    let mut stamps: Vec<i64> = events
        .iter()
        .filter(|e| e.kind == LogEventKind::Mining)
        .filter(|e| listener.is_none() || e.listener.as_deref() == listener)
        .filter_map(|e| e.timestamp.as_deref())
        .filter_map(parse_log_timestamp_to_unix)
        .collect();
    stamps.sort_unstable();
    let first = stamps.first().copied().or(session_started_unix);
    let last = stamps.last().copied();
    match (first, last) {
        (Some(f), Some(l)) if l > f => Some((l - f) as f64),
        (Some(f), Some(l)) if session_started_unix.is_some() && l == f => None,
        _ => None,
    }
}

/// Compressed batches from a raw quantity and SDE `portionSize`
/// (for example 100 raw units become 1 compressed batch).
pub fn compressed_batches(quantity: i64, portion_size: i64) -> i64 {
    if quantity <= 0 || portion_size <= 0 {
        return 0;
    }
    quantity / portion_size
}

/// Raw units needed for one compressed batch.
pub fn compressed_portion_size(raw_portion_size: i64) -> i64 {
    if raw_portion_size <= 0 {
        1
    } else {
        raw_portion_size
    }
}

/// Hub valuation state. Absent prices are never shown as 0 ISK/hr.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HubValuation {
    AwaitingHubQuote,
    Priced { isk_per_hour: f64, total_isk: f64 },
}

impl HubValuation {
    pub fn label(&self) -> &'static str {
        match self {
            Self::AwaitingHubQuote => "Awaiting Hub Quote",
            Self::Priced { .. } => "Hub Quote",
        }
    }
}

/// Value mined volume at an optional hub price per cubic metre.
pub fn hub_valuation(yield_m3: f64, elapsed_secs: f64, price_per_m3: Option<f64>) -> HubValuation {
    let Some(price) = price_per_m3.filter(|p| *p > 0.0) else {
        tracing::debug!("[MINING] hub valuation awaiting quote yield_m3={yield_m3:.2}");
        return HubValuation::AwaitingHubQuote;
    };
    let total_isk = yield_m3.max(0.0) * price;
    HubValuation::Priced {
        isk_per_hour: isk_per_hour(total_isk, elapsed_secs),
        total_isk,
    }
}

/// Ore-hold countdown state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HoldCountdown {
    CapacityUnknown,
    Known {
        capacity_m3: f64,
        fill_fraction: f64,
        remaining_secs: Option<f64>,
    },
}

impl HoldCountdown {
    pub fn label(&self) -> &'static str {
        match self {
            Self::CapacityUnknown => "Capacity Unknown",
            Self::Known { .. } => "Ore Hold",
        }
    }
}

/// Hold capacity from the two SDE hold attributes, mining hold first.
pub fn hold_capacity_m3(
    mining_hold: Option<f64>,
    specialized_ore_hold: Option<f64>,
) -> Option<f64> {
    mining_hold
        .filter(|v| *v > 0.0)
        .or_else(|| specialized_ore_hold.filter(|v| *v > 0.0))
}

/// Hold capacity for an observed ship type through the Dogma catalogue.
pub fn hold_capacity_for_ship(dogma: &DogmaCatalogue, ship_type_id: Option<i64>) -> Option<f64> {
    let ship_type_id = ship_type_id?;
    let capacity = hold_capacity_m3(
        dogma.attribute(ship_type_id, MINING_HOLD_ATTRIBUTE_ID),
        dogma.attribute(ship_type_id, SPECIALIZED_ORE_HOLD_ATTRIBUTE_ID),
    );
    tracing::debug!(
        "[MINING] hold capacity resolved known={}",
        capacity.is_some()
    );
    capacity
}

/// Countdown until the hold fills at the current yield rate.
pub fn hold_countdown(
    capacity_m3: Option<f64>,
    current_m3: f64,
    rate_m3_per_hour: f64,
) -> HoldCountdown {
    let Some(capacity) = capacity_m3.filter(|v| *v > 0.0) else {
        return HoldCountdown::CapacityUnknown;
    };
    let current = current_m3.clamp(0.0, capacity);
    let remaining_secs = if rate_m3_per_hour > 0.0 {
        Some(((capacity - current) / rate_m3_per_hour * 3600.0).max(0.0))
    } else {
        None
    };
    HoldCountdown::Known {
        capacity_m3: capacity,
        fill_fraction: current / capacity,
        remaining_secs,
    }
}

/// Per-character totals for multi-box fleet aggregation.
#[derive(Debug, Clone, PartialEq)]
pub struct CharacterMiningTotals {
    pub character_name: String,
    pub totals: SessionTotals,
}

/// Sum every character's session into one fleet total.
pub fn fleet_totals(characters: &[CharacterMiningTotals]) -> SessionTotals {
    let mut out = SessionTotals::default();
    for character in characters {
        out.yield_m3 += character.totals.yield_m3.max(0.0);
        out.residue_m3 += character.totals.residue_m3.max(0.0);
        out.critical_m3 += character.totals.critical_m3.max(0.0);
        out.criticals += character.totals.criticals;
        out.samples += character.totals.samples;
    }
    tracing::debug!("[MINING] fleet totals characters={}", characters.len());
    out
}

/// One ESI mining ledger row after name resolution by the caller.
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerRow {
    pub date: String,
    pub ore_name: String,
    pub quantity: i64,
    pub volume_m3: f64,
}

/// Merge ESI ledger volume into a live session total.
pub fn merged_yield_m3(session: &SessionTotals, ledger: &[LedgerRow]) -> f64 {
    let ledger_m3: f64 = ledger.iter().map(|r| r.volume_m3.max(0.0)).sum();
    session.yield_m3.max(0.0) + ledger_m3
}

fn ascii_lower_copy(body: &str) -> String {
    // ASCII-only lowercasing maps bytes 1:1, so offsets found in the
    // copy are valid offsets into the original even for non-ASCII text.
    let bytes: Vec<u8> = body.bytes().map(|b| b.to_ascii_lowercase()).collect();
    String::from_utf8(bytes).unwrap_or_else(|_| body.to_string())
}

fn extract_m3_near(body: &str, keyword: &str) -> Option<f64> {
    let lower = ascii_lower_copy(body);
    let start = lower.find(&ascii_lower_copy(keyword))?;
    let tail = &body[start + keyword.len()..];
    let mut chars = tail.chars().peekable();
    while let Some(c) = chars.peek().copied() {
        if c.is_ascii_digit() || c == '.' {
            break;
        }
        chars.next();
    }
    let mut text = String::new();
    for c in chars {
        if c.is_ascii_digit() || c == '.' || c == ',' {
            text.push(c);
        } else {
            break;
        }
    }
    text.replace(',', "").parse::<f64>().ok()
}

fn parse_grouped_number(text: &str) -> Option<f64> {
    let cleaned: String = text
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.' || *c == ',')
        .collect();
    cleaned
        .replace(',', "")
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}

fn ore_name_after_units(body: &str) -> Option<String> {
    let lower = ascii_lower_copy(body);
    let at = lower.find("units of")?;
    let after = body[at + "units of".len()..].trim();
    let name: String = after
        .chars()
        .take_while(|c| c.is_alphabetic() || *c == ' ')
        .collect();
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn units_before_units_of(body: &str) -> Option<f64> {
    let lower = ascii_lower_copy(body);
    let at = lower.find("units of")?;
    let before = &body[..at];
    let token = before
        .split(|c: char| !(c.is_ascii_digit() || c == ',' || c == '.'))
        .rfind(|s| !s.is_empty())?;
    parse_grouped_number(token)
}

fn fixture_ore_name(body: &str) -> String {
    if let Some(after) = body.split(':').nth(1) {
        let words: Vec<&str> = after
            .split_whitespace()
            .take_while(|w| {
                w.chars().any(|c| c.is_alphabetic()) && !w.chars().any(|c| c.is_ascii_digit())
            })
            .collect();
        let name = words.join(" ");
        if !name.is_empty() {
            return name;
        }
    }
    "Ore".to_string()
}

/// Parse one mining log body. Real EVE format
/// `You mined 1,071 units of Veldspar` converts units -> m3 through
/// `volume_of` (SDE volume per unit, resolved by ore name); unknown
/// ores return `None` and are counted as skipped by the aggregator,
/// never counted as `m3 = units`. The legacy fixture format
/// `Mining yield: Veldspar 120 m3 residue 30 m3` keeps working.
pub fn parse_mining_log_body(
    body: &str,
    volume_of: &dyn Fn(&str) -> Option<f64>,
) -> Option<MiningSample> {
    let stripped = strip_markup(body);
    let body = stripped.as_str();
    let lower = ascii_lower_copy(body);
    let lines = parse_mining_lines(body);
    if let Some(mined) = lines.iter().find(|l| l.part != CyclePart::Residue) {
        let ore_name = mined.ore.clone()?;
        let volume = volume_of(&ore_name).filter(|v| v.is_finite() && *v > 0.0)?;
        let yield_m3 = mined.units as f64 * volume;
        // Older clients log the residue in units on the same line.
        let residue_m3 = lines
            .iter()
            .find(|l| l.part == CyclePart::Residue)
            .map_or(0.0, |l| l.units as f64 * volume);
        let critical_m3 = if mined.part == CyclePart::Critical {
            yield_m3
        } else {
            0.0
        };
        return Some(MiningSample {
            ore_name,
            yield_m3,
            residue_m3,
            critical_m3,
        });
    }
    if !lines.is_empty() || malformed_mining_line(body) {
        // A residue line names no ore; the session total places it. A
        // malformed line of a known form is refused, not read loosely.
        return None;
    }
    if lower.contains("units of") {
        let ore_name = ore_name_after_units(body)?;
        let units = units_before_units_of(body)?;
        let volume = volume_of(&ore_name)?;
        if volume <= 0.0 {
            return None;
        }
        // Residue may appear as an m3 figure in the same body.
        let residue_m3 = extract_m3_near(body, "residue")
            .or_else(|| extract_m3_near(body, "waste"))
            .unwrap_or(0.0);
        return Some(MiningSample {
            ore_name,
            yield_m3: units * volume,
            residue_m3,
            critical_m3: 0.0,
        });
    }
    let yield_m3 = extract_m3_near(body, "yield")
        .or_else(|| extract_m3_near(body, "mined"))
        .or_else(|| extract_m3_near(body, "m3"))
        .or_else(|| extract_m3_near(body, "m³"))?;
    let residue_m3 = extract_m3_near(body, "residue")
        .or_else(|| extract_m3_near(body, "waste"))
        .unwrap_or(0.0);
    Some(MiningSample {
        ore_name: fixture_ore_name(body),
        yield_m3,
        residue_m3,
        critical_m3: 0.0,
    })
}

fn accumulate(totals: &mut SessionTotals, sample: MiningSample) {
    totals.yield_m3 += sample.yield_m3.max(0.0);
    totals.residue_m3 += sample.residue_m3.max(0.0);
    if sample.critical_m3 > 0.0 {
        totals.critical_m3 += sample.critical_m3;
        totals.criticals += 1;
    }
    totals.samples += 1;
    if let Some(entry) = totals
        .by_ore
        .iter_mut()
        .find(|o| o.ore_name == sample.ore_name)
    {
        entry.yield_m3 += sample.yield_m3.max(0.0);
        entry.residue_m3 += sample.residue_m3.max(0.0);
    } else {
        totals.by_ore.push(OreTotal {
            ore_name: sample.ore_name,
            yield_m3: sample.yield_m3.max(0.0),
            residue_m3: sample.residue_m3.max(0.0),
        });
    }
}

/// Derive session totals from the shell's recent-log-event ring.
pub fn session_totals_from_log_events(
    events: &[LogEvent],
    volume_of: &dyn Fn(&str) -> Option<f64>,
) -> SessionTotals {
    session_totals_scoped(events, None, true, volume_of)
}

/// Listener-scoped session totals for the ACTIVE character. Events
/// whose listener differs never mix into this total.
pub fn session_totals_for_listener(
    events: &[LogEvent],
    listener: Option<&str>,
    volume_of: &dyn Fn(&str) -> Option<f64>,
) -> SessionTotals {
    session_totals_scoped(events, listener, false, volume_of)
}

fn session_totals_scoped(
    events: &[LogEvent],
    listener: Option<&str>,
    all_listeners: bool,
    volume_of: &dyn Fn(&str) -> Option<f64>,
) -> SessionTotals {
    let mut totals = SessionTotals::default();
    // The measured ore each listener mined last: a residue line names none.
    // A cycle of an unknown ore, or an unreadable line, clears it, so the
    // residue after it is never charged to an older ore.
    let mut last_ore: std::collections::BTreeMap<Option<String>, String> = Default::default();
    for event in events.iter().filter(|e| e.kind == LogEventKind::Mining) {
        if !all_listeners && event.listener.as_deref() != listener {
            continue;
        }
        let lines = parse_mining_lines(&event.body);
        if let [MiningLine {
            part: CyclePart::Residue,
            units,
            ore: None,
        }] = lines.as_slice()
        {
            match last_ore.get(&event.listener).and_then(|name| {
                volume_of(name)
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .map(|v| (name, v))
            }) {
                Some((name, volume)) => {
                    let lost = *units as f64 * volume;
                    totals.residue_m3 += lost;
                    if let Some(entry) = totals.by_ore.iter_mut().find(|o| &o.ore_name == name) {
                        entry.residue_m3 += lost;
                    }
                }
                None => {
                    totals.unplaced_residue_units =
                        totals.unplaced_residue_units.saturating_add(*units)
                }
            }
            continue;
        }
        match parse_mining_log_body(&event.body, volume_of) {
            Some(sample) => {
                last_ore.insert(event.listener.clone(), sample.ore_name.clone());
                accumulate(&mut totals, sample)
            }
            None if malformed_mining_line(&event.body) => {
                last_ore.remove(&event.listener);
                totals.malformed_lines += 1;
            }
            None if !lines.is_empty() => {
                // A cycle of an ore whose volume is unknown: its units, and
                // any residue on the same line, stay apart from every m3.
                last_ore.remove(&event.listener);
                for line in &lines {
                    if line.part == CyclePart::Residue {
                        totals.unplaced_residue_units =
                            totals.unplaced_residue_units.saturating_add(line.units);
                    } else {
                        totals.unknown_ore_units =
                            totals.unknown_ore_units.saturating_add(line.units);
                    }
                }
                totals.skipped_unknown_ore += 1;
            }
            None if ascii_lower_copy(&event.body).contains("units of") => {
                last_ore.remove(&event.listener);
                totals.skipped_unknown_ore += 1
            }
            None => {}
        }
    }
    tracing::debug!(
        "[MINING] session totals samples={} criticals={} skipped_unknown={} unknown_units={} unplaced_residue={} malformed={}",
        totals.samples,
        totals.criticals,
        totals.skipped_unknown_ore,
        totals.unknown_ore_units,
        totals.unplaced_residue_units,
        totals.malformed_lines
    );
    totals
}

/// Per-listener fleet totals for a multi-box summary line.
pub fn fleet_totals_from_log_events(
    events: &[LogEvent],
    volume_of: &dyn Fn(&str) -> Option<f64>,
) -> Vec<CharacterMiningTotals> {
    let mut listeners: Vec<Option<String>> = Vec::new();
    for e in events.iter().filter(|e| e.kind == LogEventKind::Mining) {
        if !listeners.contains(&e.listener) {
            listeners.push(e.listener.clone());
        }
    }
    listeners
        .iter()
        .map(|listener| CharacterMiningTotals {
            character_name: listener
                .clone()
                .unwrap_or_else(|| "Unknown listener".to_string()),
            totals: session_totals_for_listener(events, listener.as_deref(), volume_of),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{LogEvent, LogEventKind, LogSource};

    #[test]
    fn residue_ratio_exact_math() {
        assert_eq!(residue_ratio(90.0, 10.0), 0.1);
        assert_eq!(residue_ratio(0.0, 0.0), 0.0);
        assert!((residue_ratio(75.0, 25.0) - 0.25).abs() < 1e-12);
        assert_eq!(residue_ratio(-5.0, 10.0), 1.0);
    }

    #[test]
    fn compressed_portion_100_to_1() {
        assert_eq!(compressed_batches(250, 100), 2);
        assert_eq!(compressed_batches(100, 100), 1);
        assert_eq!(compressed_batches(99, 100), 0);
        assert_eq!(compressed_batches(10, 0), 0);
        assert_eq!(compressed_portion_size(100), 100);
    }

    #[test]
    fn rolling_rates_and_valuation_absent() {
        assert_eq!(m3_per_hour(360.0, 3600.0), 360.0);
        assert_eq!(m3_per_hour(10.0, 0.0), 0.0);
        assert_eq!(isk_per_hour(7200.0, 3600.0), 7200.0);
        assert_eq!(
            hub_valuation(100.0, 3600.0, None),
            HubValuation::AwaitingHubQuote
        );
        assert_eq!(HubValuation::AwaitingHubQuote.label(), "Awaiting Hub Quote");
        match hub_valuation(100.0, 3600.0, Some(50.0)) {
            HubValuation::Priced {
                isk_per_hour,
                total_isk,
            } => {
                assert_eq!(total_isk, 5000.0);
                assert_eq!(isk_per_hour, 5000.0);
            }
            other => panic!("expected priced, got {other:?}"),
        }
    }

    #[test]
    fn countdown_unknown_and_known() {
        assert_eq!(
            hold_countdown(None, 10.0, 100.0),
            HoldCountdown::CapacityUnknown
        );
        assert_eq!(HoldCountdown::CapacityUnknown.label(), "Capacity Unknown");
        assert_eq!(hold_capacity_m3(None, Some(5000.0)), Some(5000.0));
        assert_eq!(hold_capacity_m3(Some(12000.0), Some(5000.0)), Some(12000.0));
        match hold_countdown(Some(1000.0), 250.0, 500.0) {
            HoldCountdown::Known {
                fill_fraction,
                remaining_secs,
                ..
            } => {
                assert_eq!(fill_fraction, 0.25);
                assert_eq!(remaining_secs, Some(5400.0));
            }
            other => panic!("expected known, got {other:?}"),
        }
    }

    #[test]
    fn fleet_aggregation_and_ledger_merge() {
        let chars = vec![
            CharacterMiningTotals {
                character_name: "A".into(),
                totals: SessionTotals {
                    yield_m3: 100.0,
                    residue_m3: 10.0,
                    samples: 2,
                    ..Default::default()
                },
            },
            CharacterMiningTotals {
                character_name: "B".into(),
                totals: SessionTotals {
                    yield_m3: 50.0,
                    residue_m3: 5.0,
                    samples: 1,
                    ..Default::default()
                },
            },
        ];
        let fleet = fleet_totals(&chars);
        assert_eq!(fleet.yield_m3, 150.0);
        assert_eq!(fleet.residue_m3, 15.0);
        let ledger = vec![LedgerRow {
            date: "2026-11-28".into(),
            ore_name: "Veldspar".into(),
            quantity: 100,
            volume_m3: 10.0,
        }];
        assert_eq!(merged_yield_m3(&fleet, &ledger), 160.0);
    }

    #[test]
    fn session_totals_from_mining_log_events() {
        let ev = |kind, body: &str| LogEvent {
            source: LogSource::GameLog,
            kind,
            timestamp: None,
            listener: None,
            channel: None,
            speaker: None,
            body: body.into(),
        };
        let events = vec![
            ev(
                LogEventKind::Mining,
                "Mining yield: Veldspar 120 m3 residue 30 m3",
            ),
            ev(LogEventKind::Combat, "yield 999 m3"),
            ev(LogEventKind::Mining, "no volumes here"),
        ];
        let totals = session_totals_from_log_events(&events, &|_| None);
        assert_eq!(totals.samples, 1);
        assert_eq!(totals.yield_m3, 120.0);
        assert_eq!(totals.residue_m3, 30.0);
        assert_eq!(totals.residue_ratio(), 0.2);
        assert_eq!(totals.by_ore[0].ore_name, "Veldspar");
    }

    #[test]
    fn real_format_units_convert_through_sde_volume() {
        let vol = |name: &str| match name {
            "Veldspar" => Some(0.1),
            "Scordite" => Some(0.15),
            _ => None,
        };
        let sample =
            parse_mining_log_body("You mined 1,071 units of Veldspar", &vol).expect("real line");
        assert_eq!(sample.ore_name, "Veldspar");
        assert!(
            (sample.yield_m3 - 107.1).abs() < 1e-9,
            "{}",
            sample.yield_m3
        );
        // Unknown ore is skipped, never m3 = units.
        assert!(parse_mining_log_body("You mined 500 units of Unknownite", &vol).is_none());
        let fixture = parse_mining_log_body("Mining yield: Veldspar 120 m3 residue 30 m3", &vol)
            .expect("fixture");
        assert_eq!(fixture.ore_name, "Veldspar");
        assert_eq!(fixture.yield_m3, 120.0);
    }

    #[test]
    fn two_listeners_do_not_mix() {
        let vol = |_: &str| Some(0.1);
        let ev = |listener: &str, body: &str| LogEvent {
            source: LogSource::GameLog,
            kind: LogEventKind::Mining,
            timestamp: Some("2026.11.28 10:00:00".into()),
            listener: Some(listener.into()),
            channel: None,
            speaker: None,
            body: body.into(),
        };
        let events = vec![
            ev("Aria", "You mined 100 units of Veldspar"),
            ev("Marcus", "You mined 200 units of Veldspar"),
        ];
        assert_eq!(
            session_totals_for_listener(&events, Some("Aria"), &vol).yield_m3,
            10.0
        );
        assert_eq!(
            session_totals_for_listener(&events, Some("Marcus"), &vol).yield_m3,
            20.0
        );
        let fleet = fleet_totals_from_log_events(&events, &vol);
        assert_eq!(fleet.len(), 2);
        assert_eq!(fleet_totals(&fleet).yield_m3, 30.0);
        assert_eq!(session_elapsed_secs(&events, Some("Aria"), None), None);
    }

    #[test]
    fn pricing_raw_and_compressed_per_m3() {
        assert_eq!(price_per_m3_from_unit(15.0, 0.1), Some(150.0));
        // Compressed: 1400 ISK per batch / (100 units * 0.1 m3) = 140/m3.
        assert_eq!(compressed_price_per_m3(1400.0, 0.1, 100), Some(140.0));
        assert_eq!(price_per_m3_from_unit(0.0, 0.1), None);
        let totals = SessionTotals {
            yield_m3: 107.1,
            samples: 1,
            by_ore: vec![OreTotal {
                ore_name: "Veldspar".into(),
                yield_m3: 107.1,
                residue_m3: 0.0,
            }],
            ..Default::default()
        };
        let v = value_session_by_ore(
            &totals,
            &std::collections::HashMap::from([("Veldspar".to_string(), 150.0)]),
        );
        assert!(v.all_priced());
        assert!((v.priced_isk - 16065.0).abs() < 1e-6);
        let partial = value_session_by_ore(&totals, &std::collections::HashMap::new());
        assert_eq!(partial.unpriced_yield_m3, 107.1);
    }

    #[test]
    fn extract_m3_near_non_ascii_does_not_panic() {
        // İ (U+0130) lowercases to multiple bytes in Unicode; ASCII
        // lowercasing keeps byte offsets 1:1 and must not panic.
        let sample = parse_mining_log_body("\u{130}yield\u{e9} 5 m3", &|_| None);
        assert!(sample.is_some());
    }

    #[test]
    fn dogma_hold_capacity_for_mining_ship() {
        let dogma = DogmaCatalogue::load_bundled().expect("bundled dogma");
        // Retriever (17478) carries mining hold attribute 1556 in bundled SDE.
        assert_eq!(hold_capacity_for_ship(&dogma, Some(17478)), Some(27500.0));
        assert_eq!(hold_capacity_for_ship(&dogma, Some(587)), None);
        assert_eq!(hold_capacity_for_ship(&dogma, None), None);
    }

    /// Bodies exactly as the client writes them, markup and all.
    const BASE: &str = "<color=0x77ffffff>You mined <font size=12><color=#ff8dc169>1,071<color=0x77ffffff><font size=10> units of <color=#ffffffff><font size=12>Veldspar II-Grade";
    const CRIT: &str = "<color=#fff0ff0>Critical mining success!<color=0x77ffffff><font size=10> You mined an additional <color=#fff0ff0><font size=12>2,142<color=0x77ffffff><font size=10> units of <color=#ffffffff><font size=12>Veldspar II-Grade";
    const RESIDUE: &str = "<color=0x77ffffff>Additional <font size=12><color=#ffff5b>30<color=0x77ffffff><font size=10> units depleted from asteroid as residue";
    const OLD: &str = "<color=0x77ffffff>You mined <font size=12>1830<font size=10> units of <font size=12>Veldspar<font size=10> with a lost residue of <font size=12>12<font size=10> units";

    fn veldspar(name: &str) -> Option<f64> {
        name.starts_with("Veldspar").then_some(0.1)
    }

    #[test]
    fn activity_returns_catalyst_lines_parse_without_reading_markup_digits() {
        assert_eq!(
            parse_mining_lines(BASE),
            vec![MiningLine {
                part: CyclePart::Base,
                units: 1_071,
                ore: Some("Veldspar II-Grade".into()),
            }]
        );
        assert_eq!(
            parse_mining_lines(CRIT),
            vec![MiningLine {
                part: CyclePart::Critical,
                units: 2_142,
                ore: Some("Veldspar II-Grade".into()),
            }]
        );
        assert_eq!(
            parse_mining_lines(RESIDUE),
            vec![MiningLine {
                part: CyclePart::Residue,
                units: 30,
                ore: None,
            }]
        );
        let old = parse_mining_lines(OLD);
        assert_eq!(old.len(), 2);
        assert_eq!((old[0].part, old[0].units), (CyclePart::Base, 1_830));
        assert_eq!(
            (old[1].part, old[1].units, old[1].ore.as_deref()),
            (CyclePart::Residue, 12, Some("Veldspar"))
        );
        for junk in [
            "You mined -5 units of Veldspar",
            "You mined 1.5 units of Veldspar",
            "You mined 99999999999999999999 units of Veldspar",
            "Additional units depleted from asteroid as residue",
            "Critical mining success! You mined an additional units of",
            "Your Miner hits Veldspar",
        ] {
            assert!(parse_mining_lines(junk).is_empty(), "{junk}");
        }
    }

    #[test]
    fn activity_returns_catalyst_crit_spike_stays_apart_from_base_yield_and_residue() {
        let lines: Vec<MiningLine> = [BASE, BASE, CRIT, RESIDUE, BASE]
            .iter()
            .flat_map(|body| parse_mining_lines(body))
            .collect();
        let split = catalyst_split(&lines, &veldspar);
        assert_eq!(split.base_units, 3 * 1_071);
        assert_eq!(split.critical_units, 2_142);
        assert_eq!(split.residue_units, 30);
        assert_eq!((split.cycles, split.criticals), (3, 1));
        assert!((split.base_m3 - 321.3).abs() < 1e-9);
        assert!((split.critical_m3 - 214.2).abs() < 1e-9);
        assert!((split.residue_m3 - 3.0).abs() < 1e-9);
        assert_eq!(split.unmeasured_units, 0);
        // The spike is 40% of everything mined, never folded into base.
        assert!((split.critical_share().unwrap() - 214.2 / 535.5).abs() < 1e-12);

        // The live session total: crits fill the hold but stay countable,
        // residue is lost ore measured through the ore mined before it.
        let event = |body: &str| LogEvent {
            source: LogSource::GameLog,
            kind: LogEventKind::Mining,
            timestamp: Some("2026.11.28 10:00:00".into()),
            listener: Some("Aria".into()),
            channel: None,
            speaker: None,
            body: body.into(),
        };
        let events: Vec<LogEvent> = [RESIDUE, BASE, CRIT, RESIDUE]
            .into_iter()
            .map(event)
            .collect();
        let totals = session_totals_for_listener(&events, Some("Aria"), &veldspar);
        assert!((totals.yield_m3 - 321.3).abs() < 1e-9);
        assert!((totals.critical_m3 - 214.2).abs() < 1e-9);
        assert!((totals.base_m3() - 107.1).abs() < 1e-9);
        assert!((totals.residue_m3 - 3.0).abs() < 1e-9);
        assert_eq!(totals.criticals, 1);
        // The first residue line came before any ore line.
        assert_eq!(totals.unplaced_residue_units, 30);
        // An unknown ore is never measured as m3 = units.
        let unknown = catalyst_split(&parse_mining_lines(CRIT), &|_| None);
        assert_eq!((unknown.critical_units, unknown.critical_m3), (2_142, 0.0));
        assert_eq!(unknown.unmeasured_units, 2_142);
    }

    #[test]
    fn activity_returns_older_residue_is_units_not_cubic_metres() {
        let sample = parse_mining_log_body(OLD, &veldspar).expect("older line");
        assert!((sample.yield_m3 - 183.0).abs() < 1e-9);
        assert!((sample.residue_m3 - 1.2).abs() < 1e-9);
        assert_eq!(sample.critical_m3, 0.0);
        let crit = parse_mining_log_body(CRIT, &veldspar).expect("critical line");
        assert_eq!(crit.critical_m3, crit.yield_m3);
        assert!(parse_mining_log_body(RESIDUE, &veldspar).is_none());
    }

    #[test]
    fn activity_returns_catalyst_grades_resolve_through_the_bundled_catalogue() {
        let types = crate::names::FittingTypes::load_bundled().expect("bundled catalogue");
        // The catalogue names the base ore; a grade resolves to its volume.
        assert_eq!(catalogue_ore_volume(&types, None, "Veldspar"), Some(0.1));
        assert_eq!(
            catalogue_ore_volume(&types, None, "Veldspar II-Grade"),
            Some(0.1)
        );
        assert_eq!(
            catalogue_ore_volume(&types, None, "Scordite IV-Grade"),
            Some(0.15)
        );
        // A name the pilot's resolved names tie to a catalogue row (17470 is
        // Veldspar II-Grade, the catalogue's Concentrated Veldspar).
        assert_eq!(
            catalogue_ore_volume(&types, Some(17_470), "Veldspar II-Grade"),
            Some(0.1)
        );
        // Not an ore grade, or no such ore: unknown, never a guess.
        assert_eq!(
            catalogue_ore_volume(&types, None, "Unknownite II-Grade"),
            None
        );
        assert_eq!(catalogue_ore_volume(&types, None, "Veldspar Grade"), None);
        assert_eq!(catalogue_ore_volume(&types, None, "Rifter II-Grade"), None);
        assert_eq!(ore_grade_base("Dark Ochre III-Grade"), Some("Dark Ochre"));
        // Why a grade may take its base ore's volume: in the bundled
        // catalogue every named variant of an ore has the base ore's volume.
        let raw: serde_json::Value =
            serde_json::from_str(include_str!("../../assets/sde/fitting_types.json")).unwrap();
        let ores: Vec<(String, f64)> = raw["types"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["categoryId"] == 25)
            .filter_map(|t| Some((t["typeName"].as_str()?.to_owned(), t["volume"].as_f64()?)))
            .filter(|(name, _)| !name.contains("Compressed"))
            .collect();
        for base in [
            "Veldspar",
            "Scordite",
            "Pyroxeres",
            "Kernite",
            "Arkonor",
            "Mercoxit",
        ] {
            let volume = catalogue_ore_volume(&types, None, base).unwrap();
            let variants: Vec<_> = ores.iter().filter(|(n, _)| n.ends_with(base)).collect();
            assert!(variants.len() >= 3, "{base}");
            assert!(
                variants.iter().all(|(_, v)| (*v - volume).abs() < 1e-12),
                "{base}"
            );
        }
        // The shipped Catalyst lines, measured with the real catalogue.
        let volume_of = |name: &str| catalogue_ore_volume(&types, None, name);
        let sample = parse_mining_log_body(BASE, &volume_of).expect("graded ore");
        assert!((sample.yield_m3 - 107.1).abs() < 1e-9);
    }

    #[test]
    fn activity_returns_residue_after_an_unknown_ore_is_never_charged_to_an_older_one() {
        let types = crate::names::FittingTypes::load_bundled().expect("bundled catalogue");
        let volume_of = |name: &str| catalogue_ore_volume(&types, None, name);
        let event = |who: &str, body: &str| LogEvent {
            source: LogSource::GameLog,
            kind: LogEventKind::Mining,
            timestamp: Some("2026.11.28 10:00:00".into()),
            listener: Some(who.into()),
            channel: None,
            speaker: None,
            body: body.into(),
        };
        let known = "You mined 100 units of Veldspar";
        let unknown = "You mined 40 units of Mysterium II-Grade";
        let residue = "Additional 30 units depleted from asteroid as residue";
        let events = vec![
            event("Aria", known),
            event("Marcus", known),
            event("Aria", unknown),
            event("Aria", residue),
            event("Marcus", residue),
        ];
        let aria = session_totals_for_listener(&events, Some("Aria"), &volume_of);
        assert!((aria.yield_m3 - 10.0).abs() < 1e-9);
        assert_eq!(
            aria.residue_m3, 0.0,
            "nothing charged to the older Veldspar"
        );
        assert_eq!(aria.unplaced_residue_units, 30);
        assert_eq!(aria.unknown_ore_units, 40);
        assert_eq!(aria.by_ore[0].residue_m3, 0.0);
        // Marcus mined only Veldspar: his residue is Veldspar's.
        let marcus = session_totals_for_listener(&events, Some("Marcus"), &volume_of);
        assert!((marcus.residue_m3 - 3.0).abs() < 1e-9);
        assert_eq!(marcus.unplaced_residue_units, 0);
        // An older client's residue on an unknown ore's own line stays apart.
        let same_line = vec![event(
            "Aria",
            "You mined 10 units of Mysterium with a lost residue of 4 units",
        )];
        let t = session_totals_for_listener(&same_line, Some("Aria"), &volume_of);
        assert_eq!((t.unknown_ore_units, t.unplaced_residue_units), (10, 4));
        assert_eq!(t.residue_m3, 0.0);
    }

    #[test]
    fn activity_returns_malformed_counts_never_reach_the_loose_legacy_reading() {
        let volume_of = |name: &str| (name == "Veldspar").then_some(0.1);
        let event = |body: &str| LogEvent {
            source: LogSource::GameLog,
            kind: LogEventKind::Mining,
            timestamp: Some("2026.11.28 10:00:00".into()),
            listener: Some("Aria".into()),
            channel: None,
            speaker: None,
            body: body.into(),
        };
        let malformed = [
            "You mined -5 units of Veldspar",
            "You mined 1.5 units of Veldspar",
            "You mined 99999999999999999999 units of Veldspar",
            "You mined 1,0,71 units of Veldspar",
            "You mined 10,71 units of Veldspar",
            "You mined 1071, units of Veldspar",
            "You mined ,071 units of Veldspar",
            "You mined 1,0710 units of Veldspar",
            "You mined 100 units of Veldspar with a lost residue of -3 units",
            "Critical mining success! You mined an additional -2 units of Veldspar",
            "Additional 1.5 units depleted from asteroid as residue",
        ];
        for body in malformed {
            assert!(malformed_mining_line(body), "{body}");
            assert!(parse_mining_log_body(body, &volume_of).is_none(), "{body}");
        }
        let events: Vec<LogEvent> = malformed
            .iter()
            .copied()
            .chain(["You mined 1,071 units of Veldspar"])
            .map(event)
            .collect();
        let t = session_totals_for_listener(&events, Some("Aria"), &volume_of);
        assert_eq!(t.malformed_lines, malformed.len());
        assert_eq!(t.samples, 1, "only the well-formed line counts");
        assert!((t.yield_m3 - 107.1).abs() < 1e-9);
        // Grouped thousands are read exactly.
        assert_eq!(
            parse_mining_lines("You mined 1,234,567 units of Veldspar")[0].units,
            1_234_567
        );
        // The legacy volume forms still read as before.
        let fixture =
            parse_mining_log_body("Mining yield: Veldspar 120 m3 residue 30 m3", &volume_of)
                .expect("fixture form");
        assert!((fixture.residue_m3 - 30.0).abs() < 1e-9);
        assert!(!malformed_mining_line(
            "Mining yield: Veldspar 120 m3 residue 30 m3"
        ));
        assert!(!malformed_mining_line("Your Miner hits Veldspar"));
    }
}
