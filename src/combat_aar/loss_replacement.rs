//! Loss replacement (#697): the pure rules that turn one lost ship into a
//! buy list and a reimbursement request.
//!
//! Three jobs live here, with no storage, no network and no egui.
//!
//! 1. Read the kill report text a pilot copies in game. Only the victim,
//!    the hull, the system, the time and the item lines are kept. The
//!    attackers and every other line are read past and never stored.
//! 2. Work out how many units still have to be bought. A dropped item
//!    counts as recovered only when the pilot says so, and a recovered
//!    unit that is already back in the hangar is never subtracted a
//!    second time on top of the hangar's own count.
//! 3. Write the reimbursement request from the fields the pilot ticked.
//!    Every value is checked with [`vet`] before it is given a label,
//!    stored or shared, so that a link, a file path, a token, a game
//!    identifier, a pasted log line or another linked pilot's name is
//!    refused. The finished text is checked once more by [`scrub`].
//!
//! Nothing here decides whether a loss is eligible for reimbursement and
//! nothing here sends anything anywhere.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Longest text accepted as a kill report.
pub const MAX_REPORT_BYTES: usize = 64 * 1024;
/// Most distinct item lines kept from one kill report.
pub const MAX_ITEM_LINES: usize = 400;
/// Largest quantity accepted on one line or after merging lines.
pub const MAX_UNITS: i64 = 1_000_000_000;
/// Longest name kept from a kill report.
pub const MAX_NAME_CHARS: usize = 100;
/// How far outside the logged fight a kill report's time may fall and
/// still count as the same fight. The game stamps a kill report to the
/// minute, so the report can read up to a minute early.
pub const TIME_SLACK_SECS: i64 = 120;
/// Longest note or insurance line a pilot can add to a request.
pub const MAX_NOTE_CHARS: usize = 600;
/// What a removed line or value is replaced with in a request.
pub const REMOVED: &str = "[removed]";
/// What an item is called when its pasted name reads as an identifier.
pub const UNKNOWN_ITEM: &str = "Unknown Item";

// ---------------------------------------------------------------------------
// Kill report
// ---------------------------------------------------------------------------

/// Where an item sat on the lost ship, from the tag the game writes after
/// it. An untagged line is a fitted module or its loaded charge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Bay {
    Fitted,
    Drones,
    Cargo,
    Implant,
}

impl Bay {
    pub fn label(self) -> &'static str {
        match self {
            Bay::Fitted => "Fitted",
            Bay::Drones => "Drone bay",
            Bay::Cargo => "Cargo",
            Bay::Implant => "Implant",
        }
    }
}

/// One kind of item on the lost ship.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LossLine {
    pub name: String,
    pub bay: Bay,
    /// A blueprint copy. It has no market price.
    pub copy: bool,
    pub destroyed: i64,
    pub dropped: i64,
}

impl LossLine {
    pub fn lost(&self) -> i64 {
        self.destroyed.saturating_add(self.dropped)
    }
}

/// What is kept from a kill report. The pasted text itself is not kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LossReport {
    pub victim: String,
    pub hull: String,
    pub system: Option<String>,
    /// Time of the loss, seconds since 1970 in EVE time (UTC).
    pub at: i64,
    pub lines: Vec<LossLine>,
}

impl LossReport {
    /// Whether every name in the report may be stored. A report read by
    /// [`parse_kill_report`] always is. This is asked again before each
    /// write, whatever the report passed through on the way.
    pub fn storable(&self) -> bool {
        matches!(clean_name(&self.victim, false), Named::Kept(_))
            && matches!(clean_name(&self.hull, true), Named::Kept(_))
            && self
                .system
                .as_ref()
                .is_none_or(|system| matches!(clean_name(system, false), Named::Kept(_)))
            && self.lines.iter().all(|line| {
                line.name == UNKNOWN_ITEM || matches!(clean_name(&line.name, true), Named::Kept(_))
            })
    }

    /// Show every item for which `unknown` says so as [`UNKNOWN_ITEM`],
    /// and the ship too. Counts are kept and lines that end up with the
    /// same label, in the same bay, become one.
    pub fn mask(&mut self, unknown: impl Fn(&str) -> bool) {
        if unknown(&self.hull) {
            self.hull = UNKNOWN_ITEM.to_string();
        }
        let mut kept: Vec<LossLine> = Vec::new();
        for mut line in std::mem::take(&mut self.lines) {
            if unknown(&line.name) {
                line.name = UNKNOWN_ITEM.to_string();
            }
            match kept.iter_mut().find(|known| {
                known.bay == line.bay && known.copy == line.copy && known.name == line.name
            }) {
                Some(known) => {
                    known.destroyed = known.destroyed.saturating_add(line.destroyed);
                    known.dropped = known.dropped.saturating_add(line.dropped);
                }
                None => kept.push(line),
            }
        }
        self.lines = kept;
    }

    /// The time as the game writes it.
    pub fn time_text(&self) -> String {
        chrono::DateTime::from_timestamp(self.at, 0)
            .map(|at| at.format("%Y.%m.%d %H:%M:%S").to_string())
            .unwrap_or_else(|| "unknown".to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    Empty,
    TooLong,
    NotAKillReport,
    NoVictim,
    NoHull,
    /// The 1-based line of the pasted text that is not an item.
    BadLine(usize),
    TooManyLines,
    /// The text names two victims, two ships or two times, or repeats a
    /// section: more than one kill report, or one that was edited.
    Conflict,
}

impl ParseError {
    pub fn label(self) -> String {
        match self {
            ParseError::Empty => "Paste the kill report text first.".to_string(),
            ParseError::TooLong => "That text is too long to be one kill report.".to_string(),
            ParseError::NotAKillReport => {
                "This is not kill report text. In game, open the kill report and copy its information."
                    .to_string()
            }
            ParseError::NoVictim => "The kill report names no victim.".to_string(),
            ParseError::NoHull => "The kill report names no destroyed ship.".to_string(),
            ParseError::BadLine(line) => {
                format!("Line {line} of the kill report is not an item line.")
            }
            ParseError::TooManyLines => {
                "The kill report lists more items than can be planned.".to_string()
            }
            ParseError::Conflict => {
                "This text holds more than one kill report, or contradicts itself. Paste one kill report."
                    .to_string()
            }
        }
    }
}

/// What a pasted name turned out to be.
enum Named {
    Kept(String),
    /// It reads as an identifier, not a name.
    Identifier,
    /// It holds a link, a path, a token or a log line.
    Refused,
}

/// A name that carries a number of its own, such as `Item 2889`. The
/// catalogue has a few real ones, so this alone refuses nothing. A name
/// the catalogue does not know and that reads like this is shown as
/// [`UNKNOWN_ITEM`].
pub fn numbered(name: &str) -> bool {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word.len() >= 3 && word.bytes().all(|b| b.is_ascii_digit()))
}

/// A name worth keeping: short, and free of everything [`vet`] refuses.
/// In an item name a `#` marks an identifier as well.
fn clean_name(raw: &str, item: bool) -> Named {
    let name = tidy(raw);
    // A log line opens with a bracketed time. A few real items open
    // with a bracketed tag, such as `[CNS]`.
    let log_like = name
        .strip_prefix('[')
        .is_some_and(|rest| rest.starts_with(|c: char| c == ' ' || c.is_ascii_digit()));
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS || log_like {
        return Named::Refused;
    }
    let bare_number = name
        .chars()
        .all(|c| c.is_ascii_digit() || "+-#. ".contains(c));
    if bare_number || (item && name.contains('#')) {
        return Named::Identifier;
    }
    match find_unsafe(&name, &[], true) {
        None => Named::Kept(name),
        Some(Unsafe::Identifier) => Named::Identifier,
        Some(_) => Named::Refused,
    }
}

fn stamp(line: &str) -> Option<i64> {
    ["%Y.%m.%d %H:%M:%S", "%Y.%m.%d %H:%M"]
        .iter()
        .find_map(|format| chrono::NaiveDateTime::parse_from_str(line, format).ok())
        .map(|time| time.and_utc().timestamp())
}

/// `Name`, `Name, Qty: 12`, each optionally followed by `(Cargo)`,
/// `(Drone Bay)`, `(Implant)` or `(Copy)`.
fn item_line(raw: &str) -> Option<(String, Bay, bool, i64)> {
    let mut rest = raw.trim();
    let mut bay = None;
    let mut copy = false;
    while rest.ends_with(')') {
        let Some(open) = rest.rfind(" (") else {
            break;
        };
        let tag = rest[open + 2..rest.len() - 1].to_ascii_lowercase();
        let found = match tag.as_str() {
            "copy" => {
                copy = true;
                None
            }
            "implant" => Some(Bay::Implant),
            "drone bay" | "fighter bay" => Some(Bay::Drones),
            "cargo" | "in container" => Some(Bay::Cargo),
            other if other.ends_with(" bay") || other.ends_with(" hold") => Some(Bay::Cargo),
            other if other.ends_with(" hangar") => Some(Bay::Cargo),
            _ => break,
        };
        // The tag nearest the end of the line says where the item sat.
        bay = bay.or(found);
        rest = rest[..open].trim_end();
    }
    let (name, units) = match rest.rsplit_once(", Qty: ") {
        Some((name, quantity)) => {
            let quantity = quantity.trim();
            if quantity.is_empty() || !quantity.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (name, quantity.parse::<i64>().ok()?)
        }
        None => (rest, 1),
    };
    if !(1..=MAX_UNITS).contains(&units) {
        return None;
    }
    let name = match clean_name(name, true) {
        Named::Kept(name) => name,
        // The count is kept. The label is not.
        Named::Identifier => UNKNOWN_ITEM.to_string(),
        Named::Refused => return None,
    };
    Some((name, bay.unwrap_or(Bay::Fitted), copy, units))
}

/// Read the kill report text copied in game.
///
/// The text opens with the time, then names the victim and the destroyed
/// ship, lists the involved parties, and ends with the destroyed and the
/// dropped items. Anything else, such as a combat log or a chat log, is
/// refused whole and nothing from it is kept.
pub fn parse_kill_report(text: &str) -> Result<LossReport, ParseError> {
    if text.trim().is_empty() {
        return Err(ParseError::Empty);
    }
    if text.len() > MAX_REPORT_BYTES {
        return Err(ParseError::TooLong);
    }
    #[derive(PartialEq, PartialOrd)]
    enum Part {
        Head,
        Parties,
        Destroyed,
        Dropped,
    }
    let mut part = Part::Head;
    let mut at = None;
    // `Some(None)` is a header that was present but not a usable name.
    let (mut victim, mut hull, mut system): (Option<Option<String>>, _, _) = (None, None, None);
    let mut lines: Vec<LossLine> = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if at.is_none() {
            // Nothing is read before the time line, so a pasted log,
            // whose lines open with a bracket, is refused at once.
            at = Some(stamp(line).ok_or(ParseError::NotAKillReport)?);
            continue;
        }
        // A second time line is a second kill report.
        if stamp(line).is_some() {
            return Err(ParseError::Conflict);
        }
        let section = match line.to_ascii_lowercase().as_str() {
            "involved parties:" => Some(Part::Parties),
            "destroyed items:" => Some(Part::Destroyed),
            "dropped items:" => Some(Part::Dropped),
            _ => None,
        };
        if let Some(next) = section {
            // Each section appears once, in the game's order.
            if next <= part {
                return Err(ParseError::Conflict);
            }
            part = next;
            continue;
        }
        match part {
            Part::Head => {
                let Some((key, value)) = line.split_once(':') else {
                    continue;
                };
                let (slot, item) = match key.trim().to_ascii_lowercase().as_str() {
                    "victim" => (&mut victim, false),
                    "destroyed" => (&mut hull, true),
                    "system" => (&mut system, false),
                    _ => continue,
                };
                // A second victim, ship or system is never chosen
                // between: the text is refused.
                if slot.is_some() {
                    return Err(ParseError::Conflict);
                }
                *slot = match clean_name(value, item) {
                    Named::Kept(name) => Some(Some(name)),
                    _ => Some(None),
                };
            }
            // The other pilots in the fight are not this pilot's to keep.
            Part::Parties => {}
            Part::Destroyed | Part::Dropped => {
                let (name, bay, copy, units) =
                    item_line(line).ok_or(ParseError::BadLine(index + 1))?;
                let dropped = part == Part::Dropped;
                let entry = match lines.iter_mut().find(|known| {
                    known.bay == bay && known.copy == copy && known.name.eq_ignore_ascii_case(&name)
                }) {
                    Some(entry) => entry,
                    None => {
                        if lines.len() == MAX_ITEM_LINES {
                            return Err(ParseError::TooManyLines);
                        }
                        lines.push(LossLine {
                            name,
                            bay,
                            copy,
                            destroyed: 0,
                            dropped: 0,
                        });
                        lines.last_mut().expect("just pushed")
                    }
                };
                let count = if dropped {
                    &mut entry.dropped
                } else {
                    &mut entry.destroyed
                };
                *count = count
                    .checked_add(units)
                    .filter(|total| *total <= MAX_UNITS)
                    .ok_or(ParseError::BadLine(index + 1))?;
            }
        }
    }
    Ok(LossReport {
        victim: victim.flatten().ok_or(ParseError::NoVictim)?,
        hull: hull.flatten().ok_or(ParseError::NoHull)?,
        system: system.flatten(),
        at: at.ok_or(ParseError::NotAKillReport)?,
        lines,
    })
}

// ---------------------------------------------------------------------------
// Does the kill report belong to the selected fight?
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    Match,
    Differs,
    /// The fight on record has nothing to compare against.
    Unknown,
}

impl Check {
    pub fn label(self) -> &'static str {
        match self {
            Check::Match => "Matches",
            Check::Differs => "Differs",
            Check::Unknown => "Cannot be checked",
        }
    }
}

/// What the selected fight is known to be, from the combat log and the
/// fit attached to its report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Fight<'a> {
    pub pilot: Option<&'a str>,
    pub hull: Option<&'a str>,
    /// First logged hit, seconds since 1970.
    pub started: Option<i64>,
    pub duration_secs: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    pub pilot: Check,
    pub hull: Check,
    pub time: Check,
}

impl Binding {
    /// Only a report that agrees on pilot, hull and time binds without
    /// the pilot's explicit confirmation.
    pub fn unambiguous(&self) -> bool {
        [self.pilot, self.hull, self.time]
            .iter()
            .all(|check| *check == Check::Match)
    }
}

fn same_name(a: &str, b: &str) -> bool {
    let fold = |text: &str| {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    fold(a) == fold(b)
}

pub fn compare(report: &LossReport, fight: &Fight<'_>) -> Binding {
    let name = |known: Option<&str>, claimed: &str| match known.map(str::trim) {
        None | Some("") => Check::Unknown,
        Some(known) if same_name(known, claimed) => Check::Match,
        Some(_) => Check::Differs,
    };
    let time = match fight.started {
        None => Check::Unknown,
        Some(started) => {
            let first = started.saturating_sub(TIME_SLACK_SECS);
            let last = started
                .saturating_add(fight.duration_secs.max(0))
                .saturating_add(TIME_SLACK_SECS);
            if (first..=last).contains(&report.at) {
                Check::Match
            } else {
                Check::Differs
            }
        }
    };
    Binding {
        pilot: name(fight.pilot, &report.victim),
        hull: name(fight.hull, &report.hull),
        time,
    }
}

// ---------------------------------------------------------------------------
// How many units still have to be bought
// ---------------------------------------------------------------------------

/// What the pilot confirmed about the dropped units of one item.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recovery {
    /// Picked up and already back in the hangar the stock list counts.
    /// These are inside the hangar's own count and are never subtracted
    /// again.
    pub in_stock: i64,
    /// Picked up and kept where the stock list cannot see them.
    pub apart: i64,
    /// The hangar reading that was current when `apart` was confirmed.
    pub apart_seen: Option<Seen>,
}

/// One reading of a pilot's hangar. Two readings taken in the same
/// second still differ by their revision, which storage numbers anew for
/// every reading.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seen {
    pub revision: Option<i64>,
    pub observed: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Netting {
    pub in_stock: i64,
    /// Units kept apart that still count toward this reship.
    pub apart: i64,
    /// The hangar was read again after the pilot counted units kept
    /// apart. They may be inside the hangar count now, so they are no
    /// longer subtracted until the pilot confirms them again.
    pub apart_lapsed: bool,
    pub spares: i64,
    pub net_to_buy: i64,
}

/// The whole netting rule: `required - (free spares + units kept apart)`,
/// never below zero.
pub fn net_to_buy(required: i64, free_spares: i64, apart: i64) -> i64 {
    required
        .max(0)
        .saturating_sub(free_spares.max(0).saturating_add(apart.max(0)))
        .max(0)
}

/// Net one item.
///
/// `dropped` caps what can be confirmed recovered, so a drop nobody
/// confirmed changes nothing. `free_spares` is `None` when the hangar
/// count cannot be trusted, and then no spare is counted at all.
/// `stock_seen` is the hangar reading in use now.
pub fn net(
    required: i64,
    dropped: i64,
    recovery: Recovery,
    stock_seen: Option<Seen>,
    free_spares: Option<i64>,
) -> Netting {
    let dropped = dropped.max(0);
    let confirmed_apart = recovery.apart.clamp(0, dropped);
    let in_stock = recovery.in_stock.clamp(0, dropped - confirmed_apart);
    // Counted only against the very reading it was confirmed under.
    let apart_lapsed = confirmed_apart > 0 && recovery.apart_seen != stock_seen;
    let apart = if apart_lapsed { 0 } else { confirmed_apart };
    let spares = free_spares.unwrap_or(0).max(0);
    Netting {
        in_stock,
        apart,
        apart_lapsed,
        spares,
        net_to_buy: net_to_buy(required, spares, apart),
    }
}

// ---------------------------------------------------------------------------
// Prices
// ---------------------------------------------------------------------------

/// Why an item carries no price. It is listed apart and never counted as
/// costing nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Unpriced {
    Abyssal,
    Mutaplasmid,
    BlueprintCopy,
    Unrecognised,
    NoQuote,
    StaleQuote,
    NoneOnSale,
    /// Fewer on sale than are needed.
    Short,
}

impl Unpriced {
    pub fn label(self) -> &'static str {
        match self {
            Unpriced::Abyssal => "Abyssal module · contracts only",
            Unpriced::Mutaplasmid => "Mutaplasmid · price by hand",
            Unpriced::BlueprintCopy => "Blueprint copy · contracts only",
            Unpriced::Unrecognised => "Name not recognised",
            Unpriced::NoQuote => "No quote yet",
            Unpriced::StaleQuote => "Quote expired or incomplete",
            Unpriced::NoneOnSale => "None on sale here",
            Unpriced::Short => "Not enough on sale here",
        }
    }
}

/// Items the market cannot price by their kind alone.
pub fn market_block(name: &str, copy: bool) -> Option<Unpriced> {
    if copy {
        return Some(Unpriced::BlueprintCopy);
    }
    let mut words = name.split_whitespace();
    if words.clone().any(|word| word == "Abyssal") {
        return Some(Unpriced::Abyssal);
    }
    words
        .any(|word| word == "Mutaplasmid")
        .then_some(Unpriced::Mutaplasmid)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Price {
    /// Every unit asked for can be bought for this much.
    Full(f64),
    /// Only `units` can be bought now, for `cost`.
    Part {
        units: i64,
        cost: f64,
    },
    None(Unpriced),
}

/// Turn a walk of the sell orders into a price. `fill` is how many units
/// the orders cover and what they cost. A cost of zero is never a price.
pub fn price(units: i64, fill: Result<(i64, f64), Unpriced>) -> Price {
    let (filled, cost) = match fill {
        Ok(fill) => fill,
        Err(why) => return Price::None(why),
    };
    if units <= 0 || !cost.is_finite() {
        return Price::None(Unpriced::NoQuote);
    }
    if filled <= 0 || cost <= 0.0 {
        return Price::None(Unpriced::NoneOnSale);
    }
    if filled >= units {
        Price::Full(cost)
    } else {
        Price::Part {
            units: filled,
            cost,
        }
    }
}

/// A total that says how much of it is missing.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Money {
    pub priced: f64,
    pub unpriced_units: i64,
    pub unpriced_lines: usize,
}

impl Money {
    pub fn add(&mut self, units: i64, price: Price) {
        if units <= 0 {
            return;
        }
        match price {
            Price::Full(cost) => self.priced += cost,
            Price::Part {
                units: covered,
                cost,
            } => {
                self.priced += cost;
                self.unpriced_units = self.unpriced_units.saturating_add(units - covered);
                self.unpriced_lines += 1;
            }
            Price::None(_) => {
                self.unpriced_units = self.unpriced_units.saturating_add(units);
                self.unpriced_lines += 1;
            }
        }
    }

    pub fn complete(&self) -> bool {
        self.unpriced_lines == 0
    }
}

// ---------------------------------------------------------------------------
// Text that must not be kept or shared
// ---------------------------------------------------------------------------

/// Why a piece of text may not be stored or put in a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Unsafe {
    LogLine,
    Link,
    Path,
    Credential,
    Identifier,
    OtherPilot,
}

impl Unsafe {
    pub fn label(self) -> &'static str {
        match self {
            Unsafe::LogLine => "a pasted log line or timestamp",
            Unsafe::Link => "a link",
            Unsafe::Path => "a file path",
            Unsafe::Credential => "something that looks like a token or password",
            Unsafe::Identifier => "a game identifier",
            Unsafe::OtherPilot => "the name of another of your pilots",
        }
    }
}

/// Characters that take no room on screen. Left in, they would let a
/// name or a path slip past a comparison.
fn invisible(c: char) -> bool {
    matches!(c, '\u{00AD}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{FEFF}')
}

/// One line with control characters turned to spaces, invisible
/// characters dropped and runs of whitespace collapsed.
fn tidy(line: &str) -> String {
    line.chars()
        .filter(|c| !invisible(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn stamp_like(bytes: &[u8]) -> bool {
    bytes.len() >= 16
        && bytes.iter().take(16).enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'.',
            10 => *b == b' ',
            13 => *b == b':',
            _ => b.is_ascii_digit(),
        })
}

/// A log timestamp anywhere in the text. `bracketed` asks only for the
/// `[ 2026.11.28 10:00:02 ]` form a combat or chat log line opens with.
fn has_stamp(flat: &str, bracketed: bool) -> bool {
    let bytes = flat.as_bytes();
    (0..bytes.len())
        .any(|at| stamp_like(&bytes[at..]) && (!bracketed || flat[..at].trim_end().ends_with('[')))
}

fn link(lower: &str) -> bool {
    if lower.contains("://") || lower.starts_with("www.") {
        return true;
    }
    // `name.tld` or `name.tld/…`, with or without a scheme.
    let bytes = lower.as_bytes();
    bytes.iter().enumerate().any(|(dot, b)| {
        if *b != b'.' || dot == 0 || !bytes[dot - 1].is_ascii_alphanumeric() {
            return false;
        }
        let tld = bytes[dot + 1..]
            .iter()
            .take_while(|b| b.is_ascii_lowercase())
            .count();
        let after = bytes.get(dot + 1 + tld);
        let known = [
            "com", "net", "org", "io", "gg", "invalid", "info", "dev", "app", "xyz",
        ]
        .contains(&&lower[dot + 1..dot + 1 + tld]);
        (2..=7).contains(&tld) && (after == Some(&b'/') || (known && after.is_none()))
    })
}

fn path(word: &str, lower: &str) -> bool {
    let bytes = word.as_bytes();
    let drive = bytes.len() > 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    // A file name: two or more characters, a dot and a known ending.
    // `.ini` is not on the list and one-letter stems are let through,
    // because real items are called `Boots.ini` and `R.Db`.
    let trimmed = lower.trim_end_matches(|c: char| !c.is_alphanumeric());
    let file = [
        ".txt", ".log", ".json", ".xml", ".yaml", ".yml", ".dat", ".db", ".sqlite", ".cfg", ".csv",
        ".zip", ".png", ".jpg", ".toml", ".pem", ".key",
    ]
    .iter()
    .any(|end| {
        trimmed.strip_suffix(end).is_some_and(|stem| {
            stem.chars()
                .rev()
                .take_while(|c| c.is_alphanumeric() || "_-".contains(*c))
                .count()
                >= 2
        })
    });
    // A colour list in brackets, as in `(black/blue/gold)`, is no path.
    let colours = word.starts_with('(')
        && word.ends_with(')')
        && word[1..word.len() - 1]
            .split('/')
            .all(|part| !part.is_empty() && part.chars().all(char::is_alphabetic));
    let slashes = if colours {
        0
    } else {
        word.matches('/').count()
    };
    word.contains('\\')
        || drive
        || file
        || word.starts_with("~/")
        || word.starts_with("./")
        || word.contains("../")
        || (word.starts_with('/') && word[1..].chars().any(char::is_alphanumeric))
        || (slashes >= 2 && word.chars().any(char::is_alphanumeric))
        || [
            "/users",
            "/home",
            "gamelogs",
            "chatlogs",
            "appdata",
            "documents/",
            "/logs",
            "logs/",
        ]
        .iter()
        .any(|mark| lower.contains(mark))
}

/// A game identifier: a run of eight or more digits, a number behind a
/// `#`, or a number named as an id. Seven digits would also strike a
/// real item name, which the catalogue test below guards.
fn identifier(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut run = 0;
    for (at, byte) in bytes.iter().enumerate() {
        run = if byte.is_ascii_digit() { run + 1 } else { 0 };
        if run >= 8 || (*byte == b'#' && bytes.get(at + 1).is_some_and(u8::is_ascii_digit)) {
            return true;
        }
    }
    let digits_follow = |rest: &str| {
        rest.trim_start_matches(|c: char| ":=#_ ".contains(c))
            .starts_with(|c: char| c.is_ascii_digit())
    };
    lower.contains("_id")
        || lower.contains("typeid")
        || lower.match_indices("id").any(|(at, _)| {
            let before = lower[..at].chars().next_back();
            before.is_none_or(|c| !c.is_alphabetic()) && digits_follow(&lower[at + 2..])
        })
}

/// The parts of a word left after its wrapping is taken off: quotes,
/// brackets and the `key=` or `key:` in front of a value.
fn pieces(word: &str) -> impl Iterator<Item = &str> {
    word.split(|c: char| "\"'`()[]{}<>,;=|:".contains(c))
        .filter(|piece| !piece.is_empty())
}

fn credential(word: &str, lower: &str) -> bool {
    let named = [
        "access_token",
        "refresh_token",
        "bearer",
        "api_key",
        "apikey",
        "authorization",
        "password",
        "passwd",
        "client_secret",
        "secret=",
        "secret:",
    ]
    .iter()
    .any(|mark| lower.contains(mark));
    named
        || pieces(word).any(|piece| {
            let bytes = piece.as_bytes();
            let opaque = bytes.len() >= 20
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.+/~".contains(b))
                && bytes.iter().any(u8::is_ascii_alphabetic)
                && bytes.iter().any(u8::is_ascii_digit);
            opaque || (bytes.len() >= 12 && piece.starts_with("eyJ"))
        })
}

fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Whether `flat` names one of `names`. A name of several words is
/// found whatever stands between its words, so doubled spaces, a line
/// break or punctuation do not hide it. A one-word name must stand as a
/// word of its own.
fn names_pilot(flat: &str, names: &[String]) -> bool {
    let lower = flat.to_lowercase();
    let squashed = squash(flat);
    names.iter().any(|name| {
        let name = tidy(name).to_lowercase();
        if name.chars().count() < 3 {
            return false;
        }
        let joined = squash(&name);
        if name.contains(' ') && joined.chars().count() >= 5 {
            return squashed.contains(&joined);
        }
        lower.match_indices(&name).any(|(start, found)| {
            let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
            edge(lower[..start].chars().next_back())
                && edge(lower[start + found.len()..].chars().next())
        })
    })
}

/// The first thing in `flat` that may not be kept or shared. `flat` is
/// already tidied. With `strict`, any log timestamp counts, as for text
/// a pilot typed or pasted. Without it only the bracketed form does, so
/// that the request's own time line passes the final check.
fn find_unsafe(flat: &str, private_names: &[String], strict: bool) -> Option<Unsafe> {
    let lower = flat.to_lowercase();
    let marked = ["(combat)", "(notify)", "(question)", "(hint)", "(none)"]
        .iter()
        .any(|mark| lower.contains(mark));
    if marked || has_stamp(flat, !strict) {
        return Some(Unsafe::LogLine);
    }
    for word in flat.split_whitespace() {
        let low = word.to_lowercase();
        if link(&low) {
            return Some(Unsafe::Link);
        }
        if path(word, &low) {
            return Some(Unsafe::Path);
        }
        if credential(word, &low) {
            return Some(Unsafe::Credential);
        }
    }
    if identifier(&lower) {
        return Some(Unsafe::Identifier);
    }
    names_pilot(flat, private_names).then_some(Unsafe::OtherPilot)
}

/// Check text a pilot typed or pasted, before it is given a label,
/// stored or shared. Returns the tidied text, or why it is refused. The
/// whole text is judged at once, so a line break or doubled spaces
/// cannot split what is being looked for.
pub fn vet(raw: &str, private_names: &[String]) -> Result<String, Unsafe> {
    let lines: Vec<String> = raw
        .lines()
        .map(tidy)
        .filter(|line| !line.is_empty())
        .collect();
    match find_unsafe(&lines.join(" "), private_names, true) {
        Some(why) => Err(why),
        None => Ok(lines.join("\n")),
    }
}

/// The last check on a finished request. Any line that still holds
/// something private is replaced whole with [`REMOVED`]. Returns the
/// text and how many lines were replaced.
pub fn scrub(text: &str, private_names: &[String]) -> (String, usize) {
    let mut removed = 0;
    let lines: Vec<String> = text
        .lines()
        .map(|raw| {
            let line = tidy(raw);
            if find_unsafe(&line, private_names, false).is_some() {
                removed += 1;
                REMOVED.to_string()
            } else {
                line
            }
        })
        .collect();
    (lines.join("\n"), removed)
}

// ---------------------------------------------------------------------------
// Reimbursement request
// ---------------------------------------------------------------------------

/// The only things a request can say. Each is left out until ticked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Field {
    Pilot,
    Hull,
    Time,
    System,
    Fit,
    LossValue,
    Outlay,
    Insurance,
    Note,
}

impl Field {
    pub const ALL: [Field; 9] = [
        Field::Pilot,
        Field::Hull,
        Field::Time,
        Field::System,
        Field::Fit,
        Field::LossValue,
        Field::Outlay,
        Field::Insurance,
        Field::Note,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Field::Pilot => "Pilot",
            Field::Hull => "Ship lost",
            Field::Time => "Time",
            Field::System => "System",
            Field::Fit => "Items lost",
            Field::LossValue => "Loss value",
            Field::Outlay => "Replacement cost",
            Field::Insurance => "Insurance note",
            Field::Note => "My note",
        }
    }
}

/// The one request kept for a loss: which fields are ticked and the two
/// lines the pilot types. Prices are not kept here. They are read fresh
/// each time the request is written out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Draft {
    pub checked: BTreeSet<Field>,
    pub insurance: String,
    pub note: String,
}

impl Draft {
    /// The draft as it may be written to storage: a typed line that
    /// holds something private is left out, ticked or not. It stays in
    /// the editor, in memory, for the pilot to fix.
    pub fn storable(&self, private_names: &[String]) -> Draft {
        let kept = |text: &str| vet(&clip(text), private_names).unwrap_or_default();
        Draft {
            checked: self.checked.clone(),
            insurance: kept(&self.insurance),
            note: kept(&self.note),
        }
    }
}

/// One lost item for the request: name, destroyed, dropped.
pub type FitLine = (String, i64, i64);

/// Everything a request may draw on. A fact reaches the text only when
/// its field is ticked.
#[derive(Debug, Clone, Copy, Default)]
pub struct Facts<'a> {
    pub pilot: &'a str,
    pub hull: &'a str,
    pub time: &'a str,
    pub system: Option<&'a str>,
    pub fit: &'a [FitLine],
    /// Totals and counts only. No item, ship or place is named in them.
    pub loss_value: Option<&'a str>,
    pub outlay: Option<&'a str>,
    /// Every linked pilot other than the one who lost the ship.
    pub private_names: &'a [String],
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    pub text: String,
    /// Lines the final check replaced with [`REMOVED`].
    pub removed: usize,
    /// Typed lines left out because of what they hold.
    pub rejected: Vec<(Field, Unsafe)>,
}

fn clip(text: &str) -> String {
    text.chars().take(MAX_NOTE_CHARS).collect()
}

/// A whole number with thousands separators, so a large count never
/// reads as an identifier.
fn count_text(units: i64) -> String {
    let digits = units.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Write the request.
///
/// A field that is not ticked contributes nothing: not its label, not
/// its value, and not a hint of it in another field's line. The two
/// money lines carry totals and counts only. Each value is checked with
/// [`vet`] before its label is put in front of it, and a typed line that
/// fails is left out and reported. The finished text is checked once
/// more by [`scrub`].
pub fn request(draft: &Draft, facts: &Facts<'_>) -> Request {
    let has = |field: Field| draft.checked.contains(&field);
    let mut removed = 0;
    let mut rejected = Vec::new();
    // A value taken from the kill report. It was checked when it was
    // read, and is checked again here against the pilot roster.
    let mut reported = |value: &str| match vet(value, facts.private_names) {
        Ok(value) => value.replace('\n', " "),
        Err(_) => {
            removed += 1;
            REMOVED.to_string()
        }
    };
    let mut lines: Vec<String> = Vec::new();
    if has(Field::Pilot) {
        lines.push(format!("Pilot: {}", reported(facts.pilot)));
    }
    if has(Field::Hull) {
        lines.push(format!("Ship lost: {}", reported(facts.hull)));
    }
    if has(Field::Time) {
        lines.push(format!("Time (EVE): {}", facts.time));
    }
    if has(Field::System) {
        lines.push(format!(
            "System: {}",
            facts
                .system
                .map(&mut reported)
                .unwrap_or_else(|| "not in the kill report".to_string())
        ));
    }
    if has(Field::Fit) {
        lines.push("Items lost:".to_string());
        if facts.fit.is_empty() {
            lines.push("- none listed".to_string());
        }
        for (name, destroyed, dropped) in facts.fit {
            let name = reported(name);
            lines.push(match (*destroyed, *dropped) {
                (destroyed, 0) => format!("- {name} x{} (destroyed)", count_text(destroyed)),
                (0, dropped) => format!("- {name} x{} (dropped)", count_text(dropped)),
                (destroyed, dropped) => format!(
                    "- {name} x{} ({} destroyed, {} dropped)",
                    count_text(destroyed.saturating_add(dropped)),
                    count_text(destroyed),
                    count_text(dropped)
                ),
            });
        }
    }
    if has(Field::LossValue) {
        lines.push(format!(
            "Loss value: {}",
            facts.loss_value.unwrap_or("not priced")
        ));
    }
    if has(Field::Outlay) {
        lines.push(format!(
            "Replacement cost now: {}",
            facts.outlay.unwrap_or("not priced")
        ));
    }
    for (field, label, typed) in [
        (Field::Insurance, "Insurance", &draft.insurance),
        (Field::Note, "Note", &draft.note),
    ] {
        if !has(field) || typed.trim().is_empty() {
            continue;
        }
        match vet(&clip(typed), facts.private_names) {
            Ok(text) => lines.push(format!("{label}: {}", text.replace('\n', " "))),
            Err(why) => rejected.push((field, why)),
        }
    }
    if lines.is_empty() {
        return Request {
            rejected,
            ..Default::default()
        };
    }
    lines.insert(0, "Ship replacement request".to_string());
    let (text, struck) = scrub(&lines.join("\n"), facts.private_names);
    Request {
        text,
        removed: removed + struck,
        rejected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const REPORT: &str = "2026.11.28 10:01:00\n\
\n\
Victim: Aria Voss\n\
Corp: Voss Logistics\n\
Alliance: None\n\
Faction: None\n\
Destroyed: Rifter\n\
System: Tama\n\
Security: 0.3\n\
Damage Taken: 9800\n\
\n\
Involved parties:\n\
\n\
Name: Kite Mondeo (laid the final blow)\n\
Security: -9.9\n\
Corp: Shadow Cartel Canary\n\
Alliance: None\n\
Faction: None\n\
Ship: Condor\n\
Weapon: Scourge Light Missile\n\
Damage Done: 3410\n\
\n\
Destroyed items:\n\
\n\
200mm AutoCannon II\n\
200mm AutoCannon II\n\
Damage Control II\n\
Republic Fleet EMP S, Qty: 480 (Cargo)\n\
\n\
Dropped items:\n\
\n\
200mm AutoCannon II\n\
200mm AutoCannon II\n\
Abyssal Stasis Webifier\n\
Nanite Repair Paste, Qty: 12 (Cargo)\n\
Warrior II, Qty: 2 (Drone Bay)\n";

    fn line<'a>(report: &'a LossReport, name: &str) -> &'a LossLine {
        report.lines.iter().find(|l| l.name == name).expect(name)
    }

    #[test]
    fn loss_replacement_kill_report_keeps_destroyed_and_dropped_stacks_apart() {
        let report = parse_kill_report(REPORT).unwrap();
        assert_eq!(report.victim, "Aria Voss");
        assert_eq!(report.hull, "Rifter");
        assert_eq!(report.system.as_deref(), Some("Tama"));
        assert_eq!(report.time_text(), "2026.11.28 10:01:00");
        let guns = line(&report, "200mm AutoCannon II");
        assert_eq!((guns.destroyed, guns.dropped, guns.lost()), (2, 2, 4));
        assert_eq!(guns.bay, Bay::Fitted);
        let ammo = line(&report, "Republic Fleet EMP S");
        assert_eq!(
            (ammo.destroyed, ammo.dropped, ammo.bay),
            (480, 0, Bay::Cargo)
        );
        let paste = line(&report, "Nanite Repair Paste");
        assert_eq!((paste.destroyed, paste.dropped), (0, 12));
        assert_eq!(line(&report, "Warrior II").bay, Bay::Drones);
        assert_eq!(report.lines.len(), 6);
    }

    #[test]
    fn loss_replacement_kill_report_never_keeps_the_other_pilots_or_extra_lines() {
        let report = parse_kill_report(REPORT).unwrap();
        let kept = serde_json::to_string(&report).unwrap();
        for private in [
            "Kite Mondeo",
            "Shadow Cartel Canary",
            "Voss Logistics",
            "Condor",
            "Scourge",
            "9800",
            "-9.9",
        ] {
            assert!(!kept.contains(private), "{private} was kept");
        }
    }

    #[test]
    fn loss_replacement_conflicting_or_concatenated_kill_reports_are_refused() {
        // A second victim, ship or system is never chosen between.
        for (from, to) in [
            ("Security: 0.3", "Victim: Somebody Else"),
            ("Security: 0.3", "Victim: Aria Voss"),
            ("Security: 0.3", "Destroyed: Punisher"),
            ("Security: 0.3", "System: Jita"),
        ] {
            let twice = REPORT.replace(from, to);
            assert_eq!(parse_kill_report(&twice), Err(ParseError::Conflict), "{to}");
        }
        // Two kill reports pasted one after the other.
        let two = format!("{REPORT}\n{REPORT}");
        assert_eq!(parse_kill_report(&two), Err(ParseError::Conflict));
        // A second time line anywhere, even among the items.
        let stamped = REPORT.replace("Damage Control II\n", "2026.11.28 10:09:00\n");
        assert_eq!(parse_kill_report(&stamped), Err(ParseError::Conflict));
        // A repeated or out-of-order section.
        let repeated = format!("{REPORT}\nDestroyed items:\n\nRifter\n");
        assert_eq!(parse_kill_report(&repeated), Err(ParseError::Conflict));
        let again = format!("{REPORT}\nDropped items:\n\nRifter\n");
        assert_eq!(parse_kill_report(&again), Err(ParseError::Conflict));
        // A header that is present but unusable is not papered over by a
        // later one either.
        let unusable = REPORT.replace("Victim: Aria Voss", "Victim: 90000001\nVictim: Aria Voss");
        assert_eq!(parse_kill_report(&unusable), Err(ParseError::Conflict));
    }

    #[test]
    fn loss_replacement_identifier_shaped_names_never_become_labels() {
        let report = |item: &str| {
            parse_kill_report(&format!(
                "2026.11.28 10:01:00\nVictim: Aria Voss\nDestroyed: Rifter\nDestroyed items:\n{item}\n"
            ))
        };
        for shaped in [
            "#2889",
            "# 2889",
            "2889",
            "90000001",
            "typeID 2889",
            "type_id=2889",
            "Module #2889",
            "id:2889",
            "Unknown 1000000012345",
        ] {
            let parsed = report(&format!("{shaped}, Qty: 3")).expect(shaped);
            assert_eq!(parsed.lines.len(), 1, "{shaped}");
            assert_eq!(parsed.lines[0].name, UNKNOWN_ITEM, "{shaped}");
            assert_eq!(parsed.lines[0].destroyed, 3, "the count is kept: {shaped}");
            assert!(parsed.storable());
            assert!(!serde_json::to_string(&parsed).unwrap().contains("2889"));
        }
        // Several of them fold into one line.
        let folded = report("#2889\n#47702, Qty: 2").unwrap();
        assert_eq!(folded.lines.len(), 1);
        assert_eq!(folded.lines[0].destroyed, 3);
        // A ship or a pilot that reads as an identifier is no ship or pilot.
        for (from, to, error) in [
            ("Destroyed: Rifter", "Destroyed: #587", ParseError::NoHull),
            (
                "Victim: Aria Voss",
                "Victim: 90000001",
                ParseError::NoVictim,
            ),
            (
                "Victim: Aria Voss",
                "Victim: #90000001",
                ParseError::NoVictim,
            ),
        ] {
            assert_eq!(
                parse_kill_report(&REPORT.replace(from, to)),
                Err(error),
                "{to}"
            );
        }
        // A name that only carries a number is left for the catalogue to
        // judge: `1000 Aurum Token` is a real item and `Item 2889` is
        // not. Names the catalogue does not know are masked.
        for (name, carries) in [
            ("Item 2889", true),
            ("1000 Aurum Token", true),
            ("Ship 58700", true),
            ("Module (2889)", true),
            ("200mm AutoCannon II", false),
            ("Damage Control II", false),
            ("10MN Afterburner II", false),
            ("Warrior II x2", false),
        ] {
            assert_eq!(numbered(name), carries, "{name}");
        }
        let mut masked =
            report("Item 2889\nItem 3000, Qty: 2\nDamage Control II\n1000 Aurum Token").unwrap();
        masked.hull = "Ship 58700".into();
        masked.mask(|name| numbered(name) && name != "1000 Aurum Token");
        assert_eq!(masked.hull, UNKNOWN_ITEM);
        let shown: Vec<(&str, i64)> = masked
            .lines
            .iter()
            .map(|line| (line.name.as_str(), line.destroyed))
            .collect();
        assert_eq!(
            shown,
            [
                (UNKNOWN_ITEM, 3),
                ("Damage Control II", 1),
                ("1000 Aurum Token", 1)
            ]
        );
        // A report built some other way is refused before storage.
        let mut forged = parse_kill_report(REPORT).unwrap();
        assert!(forged.storable());
        forged.lines[0].name = "#2889".into();
        assert!(!forged.storable());
        let mut forged = parse_kill_report(REPORT).unwrap();
        forged.system = Some("see https://example.invalid/x".into());
        assert!(!forged.storable());
    }

    #[test]
    fn loss_replacement_pasted_logs_and_malformed_text_are_refused_whole() {
        let gamelog = "[ 2026.11.28 10:00:02 ] (combat) 300 from Artem S3 - 720mm Howitzer Artillery II - Penetrates";
        assert_eq!(parse_kill_report(gamelog), Err(ParseError::NotAKillReport));
        let chat = "[ 2026.11.28 10:00:02 ] Aria Voss > rifter down in Tama";
        assert_eq!(parse_kill_report(chat), Err(ParseError::NotAKillReport));
        assert_eq!(parse_kill_report("  \n"), Err(ParseError::Empty));
        assert_eq!(
            parse_kill_report(&"x".repeat(MAX_REPORT_BYTES + 1)),
            Err(ParseError::TooLong)
        );
        assert_eq!(
            parse_kill_report("2026.11.28 10:01:00\nDestroyed: Rifter\n"),
            Err(ParseError::NoVictim)
        );
        assert_eq!(
            parse_kill_report("2026.11.28 10:01:00\nVictim: Aria Voss\n"),
            Err(ParseError::NoHull)
        );
        for bad in [
            "Damage Control II, Qty: 0",
            "Damage Control II, Qty: -3",
            "Damage Control II, Qty: lots",
            "Damage Control II, Qty: 1000000001",
            "https://example.invalid/kill/1",
            "/Users/aria/Documents/EVE/logs/Gamelogs/x.txt",
            "..\\logs\\Gamelogs\\x.txt",
            "token \"eyJhbGciOiJSUzI1NiJ9.payload\"",
            "[ 2026.11.28 10:00:02 ] (combat) 300 from somebody",
        ] {
            let text = format!(
                "2026.11.28 10:01:00\nVictim: Aria Voss\nDestroyed: Rifter\nDestroyed items:\n{bad}\n"
            );
            assert_eq!(
                parse_kill_report(&text),
                Err(ParseError::BadLine(5)),
                "{bad}"
            );
        }
    }

    #[test]
    fn loss_replacement_tags_place_an_item_and_mark_blueprint_copies() {
        assert_eq!(
            item_line("Rifter Blueprint (Copy) (Cargo)"),
            Some(("Rifter Blueprint".to_string(), Bay::Cargo, true, 1))
        );
        assert_eq!(
            item_line("Hobgoblin II, Qty: 5 (Drone Bay)"),
            Some(("Hobgoblin II".to_string(), Bay::Drones, false, 5))
        );
        assert_eq!(
            item_line("Men's 'Esquire' Coat (red/gold)"),
            Some((
                "Men's 'Esquire' Coat (red/gold)".to_string(),
                Bay::Fitted,
                false,
                1
            ))
        );
        assert_eq!(
            item_line("Helium Isotopes, Qty: 400 (Fuel Bay)").unwrap().1,
            Bay::Cargo
        );
        assert_eq!(
            item_line("Ocular Filter - Basic (Implant)").unwrap().1,
            Bay::Implant
        );
    }

    /// A hangar reading: revision and time.
    fn seen(revision: i64, observed: i64) -> Option<Seen> {
        Some(Seen {
            revision: Some(revision),
            observed,
        })
    }

    fn fight() -> Fight<'static> {
        Fight {
            pilot: Some("Aria Voss"),
            hull: Some("Rifter"),
            // 2026.11.28 10:00:02
            started: Some(1_795_860_002),
            duration_secs: 94,
        }
    }

    #[test]
    fn loss_replacement_binding_needs_pilot_hull_and_time_to_agree() {
        let report = parse_kill_report(REPORT).unwrap();
        assert_eq!(report.at, 1_795_860_060);
        let agreed = compare(&report, &fight());
        assert!(agreed.unambiguous());

        let other_pilot = compare(
            &report,
            &Fight {
                pilot: Some("Marcus Hale"),
                ..fight()
            },
        );
        assert_eq!(other_pilot.pilot, Check::Differs);
        assert!(!other_pilot.unambiguous());

        let other_hull = compare(
            &report,
            &Fight {
                hull: Some("Punisher"),
                ..fight()
            },
        );
        assert_eq!(other_hull.hull, Check::Differs);
        assert!(!other_hull.unambiguous());

        // A fight with no fit attached cannot vouch for the hull.
        let no_fit = compare(
            &report,
            &Fight {
                hull: None,
                ..fight()
            },
        );
        assert_eq!(no_fit.hull, Check::Unknown);
        assert!(!no_fit.unambiguous());

        let untimed = compare(
            &report,
            &Fight {
                started: None,
                ..fight()
            },
        );
        assert_eq!(untimed.time, Check::Unknown);
        assert!(!untimed.unambiguous());
    }

    #[test]
    fn loss_replacement_binding_time_window_is_the_fight_plus_two_minutes() {
        let mut report = parse_kill_report(REPORT).unwrap();
        let fight = fight();
        let started = fight.started.unwrap();
        for (at, expected) in [
            (started - TIME_SLACK_SECS - 1, Check::Differs),
            (started - TIME_SLACK_SECS, Check::Match),
            (started + 94 + TIME_SLACK_SECS, Check::Match),
            (started + 94 + TIME_SLACK_SECS + 1, Check::Differs),
        ] {
            report.at = at;
            assert_eq!(compare(&report, &fight).time, expected, "{at}");
        }
    }

    #[test]
    fn loss_replacement_card_example_nets_to_two_and_an_unrecovered_drop_changes_nothing() {
        // Four units required. Two dropped. One of the two was recovered
        // and is already inside the two free spares the hangar reports.
        let recovered = Recovery {
            in_stock: 1,
            ..Default::default()
        };
        let netted = net(4, 2, recovered, seen(1, 100), Some(2));
        assert_eq!(netted.net_to_buy, 2);
        assert_eq!((netted.in_stock, netted.apart, netted.spares), (1, 0, 2));
        // The second drop was never recovered: it changes nothing,
        // whether two, three or twenty units dropped.
        for dropped in [1, 2, 3, 20] {
            assert_eq!(
                net(4, dropped, recovered, seen(1, 100), Some(2)).net_to_buy,
                2
            );
        }
        // No recovery confirmed at all: the drops are not assumed back.
        assert_eq!(
            net(4, 2, Recovery::default(), seen(1, 100), Some(0)).net_to_buy,
            4
        );
    }

    #[test]
    fn loss_replacement_recovered_unit_in_the_hangar_is_never_subtracted_twice() {
        // The same recovered unit, told two ways. Held apart with one
        // spare in the hangar, or back in the hangar that now counts two.
        let apart = Recovery {
            apart: 1,
            apart_seen: seen(1, 100),
            ..Default::default()
        };
        assert_eq!(net(4, 2, apart, seen(1, 100), Some(1)).net_to_buy, 2);
        // The hangar is read again and now shows two. The unit kept
        // apart may be the second one, so it stops counting until the
        // pilot confirms it again. Three would be an under-buy.
        let reread = net(4, 2, apart, seen(2, 200), Some(2));
        assert_eq!(reread.net_to_buy, 2);
        assert!(reread.apart_lapsed);
        assert_eq!(reread.apart, 0);
        // A reading taken in the same second still has a new revision,
        // and the unit stops counting just the same (#697 review).
        let same_second = net(4, 2, apart, seen(2, 100), Some(2));
        assert!(same_second.apart_lapsed);
        assert_eq!(same_second.net_to_buy, 2, "one would be an under-buy");
        // So does a reading with the same revision and another time.
        assert!(net(4, 2, apart, seen(1, 101), Some(2)).apart_lapsed);
        // Confirmed against the new reading, it counts again.
        let again = Recovery {
            apart_seen: seen(2, 200),
            ..apart
        };
        assert_eq!(net(4, 2, again, seen(2, 200), Some(2)).net_to_buy, 1);
    }

    #[test]
    fn loss_replacement_recoveries_are_capped_by_what_dropped() {
        let greedy = Recovery {
            in_stock: 9,
            apart: 9,
            apart_seen: None,
        };
        let netted = net(4, 2, greedy, None, Some(0));
        assert_eq!(
            (netted.apart, netted.in_stock, netted.net_to_buy),
            (2, 0, 2)
        );
        let negative = Recovery {
            in_stock: -4,
            apart: -4,
            apart_seen: None,
        };
        assert_eq!(net(4, 2, negative, None, Some(0)).net_to_buy, 4);
        // Nothing dropped, so nothing can have been recovered.
        assert_eq!(net(4, 0, greedy, None, Some(0)).net_to_buy, 4);
        // More spares than needed never goes below zero.
        assert_eq!(net(4, 0, Recovery::default(), None, Some(50)).net_to_buy, 0);
        assert_eq!(net_to_buy(i64::MAX, i64::MAX, i64::MAX), 0);
        assert_eq!(net_to_buy(-3, 0, 0), 0);
    }

    #[test]
    fn loss_replacement_untrusted_hangar_counts_no_spares() {
        let netted = net(4, 2, Recovery::default(), seen(1, 100), None);
        assert_eq!((netted.spares, netted.net_to_buy), (0, 4));
    }

    #[test]
    fn loss_replacement_abyssal_mutaplasmid_and_copies_are_flagged_by_kind() {
        assert_eq!(
            market_block("Abyssal Stasis Webifier", false),
            Some(Unpriced::Abyssal)
        );
        assert_eq!(
            market_block("Small Abyssal Armor Repairer", false),
            Some(Unpriced::Abyssal)
        );
        assert_eq!(
            market_block("Unstable Stasis Webifier Mutaplasmid", false),
            Some(Unpriced::Mutaplasmid)
        );
        assert_eq!(
            market_block("Rifter Blueprint", true),
            Some(Unpriced::BlueprintCopy)
        );
        assert_eq!(market_block("Stasis Webifier II", false), None);
    }

    #[test]
    fn loss_replacement_a_missing_or_zero_price_is_never_a_price() {
        assert_eq!(price(3, Ok((3, 300.0))), Price::Full(300.0));
        assert_eq!(
            price(3, Ok((1, 100.0))),
            Price::Part {
                units: 1,
                cost: 100.0
            }
        );
        assert_eq!(price(3, Ok((0, 0.0))), Price::None(Unpriced::NoneOnSale));
        assert_eq!(price(3, Ok((3, 0.0))), Price::None(Unpriced::NoneOnSale));
        assert_eq!(price(3, Ok((3, f64::NAN))), Price::None(Unpriced::NoQuote));
        assert_eq!(
            price(3, Err(Unpriced::Abyssal)),
            Price::None(Unpriced::Abyssal)
        );
        let mut total = Money::default();
        total.add(3, Price::Full(300.0));
        total.add(1, Price::None(Unpriced::Abyssal));
        total.add(
            5,
            Price::Part {
                units: 2,
                cost: 50.0,
            },
        );
        total.add(0, Price::None(Unpriced::NoQuote));
        assert_eq!(total.priced, 350.0);
        assert_eq!((total.unpriced_units, total.unpriced_lines), (4, 2));
        assert!(!total.complete());
    }

    fn facts<'a>(fit: &'a [FitLine], private: &'a [String]) -> Facts<'a> {
        Facts {
            pilot: "Aria Voss",
            hull: "Rifter",
            time: "2026.11.28 10:01:00",
            system: Some("Tama"),
            fit,
            loss_value: Some("at least 1,250,000.00 ISK, 1 item not priced"),
            outlay: Some("640,000.00 ISK"),
            private_names: private,
        }
    }

    #[test]
    fn loss_replacement_request_holds_only_the_ticked_fields() {
        let fit = vec![("Damage Control II".to_string(), 1, 0)];
        let mut draft = Draft {
            insurance: "Platinum cover".into(),
            note: "Canary private note".into(),
            ..Default::default()
        };
        // Nothing ticked: nothing at all, not even a heading.
        assert_eq!(request(&draft, &facts(&fit, &[])), Request::default());
        // Each field alone brings its own line and no other field's value.
        let values = [
            (Field::Pilot, "Aria Voss"),
            (Field::Hull, "Rifter"),
            (Field::Time, "2026.11.28 10:01:00"),
            (Field::System, "Tama"),
            (Field::Fit, "Damage Control II"),
            (Field::LossValue, "1,250,000.00 ISK"),
            (Field::Outlay, "640,000.00 ISK"),
            (Field::Insurance, "Platinum cover"),
            (Field::Note, "Canary private note"),
        ];
        for (field, _) in values {
            draft.checked = BTreeSet::from([field]);
            let text = request(&draft, &facts(&fit, &[])).text;
            assert_eq!(
                text.lines().count(),
                if field == Field::Fit { 3 } else { 2 }
            );
            for (other, value) in values {
                assert_eq!(
                    text.contains(value),
                    other == field,
                    "{field:?} against {other:?} in {text}"
                );
            }
        }
        draft.checked = Field::ALL.into_iter().collect();
        let all = request(&draft, &facts(&fit, &[]));
        assert_eq!((all.removed, all.rejected.len()), (0, 0));
        assert_eq!(
            all.text,
            "Ship replacement request\n\
             Pilot: Aria Voss\n\
             Ship lost: Rifter\n\
             Time (EVE): 2026.11.28 10:01:00\n\
             System: Tama\n\
             Items lost:\n\
             - Damage Control II x1 (destroyed)\n\
             Loss value: at least 1,250,000.00 ISK, 1 item not priced\n\
             Replacement cost now: 640,000.00 ISK\n\
             Insurance: Platinum cover\n\
             Note: Canary private note"
        );
    }

    #[test]
    fn loss_replacement_typed_text_is_refused_before_it_is_labelled() {
        let private = vec!["Marcus Hale".to_string(), "Silas".to_string()];
        // Each of these got through, or could have, when a label was put
        // in front first and words were judged one at a time.
        let refused = [
            // A chat or combat line on the first line of the box.
            (
                "[ 2026.11.28 10:00:05 ] Aria Voss > need reps",
                Unsafe::LogLine,
            ),
            ("[2026.11.28 10:00:05] Fleet > x", Unsafe::LogLine),
            ("2026.11.28 10:00:05 Aria Voss > need reps", Unsafe::LogLine),
            (
                "ok\n  [ 2026.11.28 10:00:02 ] (combat) 300 from Artem",
                Unsafe::LogLine,
            ),
            ("300 from Artem (combat) Penetrates", Unsafe::LogLine),
            // Credentials in quotes, brackets or behind a key.
            (
                "token \"eyJhbGciOiJSUzI1NiJ9.payload.sig\"",
                Unsafe::Credential,
            ),
            ("('kX9fQ2mZ7pL4vT8wB1nC6yR3dH5jS0aG')", Unsafe::Credential),
            ("key=kX9fQ2mZ7pL4vT8wB1nC6yR3", Unsafe::Credential),
            ("<kX9fQ2mZ7pL4vT8wB1nC6yR3dH5jS0aG>", Unsafe::Credential),
            ("my refresh_token is short", Unsafe::Credential),
            ("Authorization: Bearer abc", Unsafe::Credential),
            ("password hunter2", Unsafe::Credential),
            // Paths with spaces in them, and relative ones.
            ("/Users/jeff cox/Documents/EVE/logs/x", Unsafe::Path),
            ("C:\\Users\\Jeff Cox\\Documents\\EVE", Unsafe::Path),
            ("see ../EVE/logs/Fleet", Unsafe::Path),
            ("see ./notes", Unsafe::Path),
            ("in EVE/logs/Gamelogs/2026 11 28", Unsafe::Path),
            ("file 20261128.txt has it", Unsafe::Path),
            ("~/eve/notes", Unsafe::Path),
            ("My Documents/EVE", Unsafe::Path),
            // Links, with and without a scheme.
            ("https://zkillboard.com/kill/1/", Unsafe::Link),
            ("zkillboard.com/kill/1/", Unsafe::Link),
            ("see zkillboard.com", Unsafe::Link),
            ("www.example.invalid", Unsafe::Link),
            // Identifiers.
            ("pilot 2112345678", Unsafe::Identifier),
            ("lost #2889", Unsafe::Identifier),
            ("typeID 2889", Unsafe::Identifier),
            ("character_id 5", Unsafe::Identifier),
            ("id=42", Unsafe::Identifier),
            // Another linked pilot, however the name is spaced or split.
            ("FC was Marcus Hale", Unsafe::OtherPilot),
            ("FC was marcus  hale", Unsafe::OtherPilot),
            ("FC was Marcus\u{00A0}\u{00A0}Hale", Unsafe::OtherPilot),
            ("FC was Marcus\nHale", Unsafe::OtherPilot),
            ("FC was Marcus\tHale", Unsafe::OtherPilot),
            ("FC was Marcus\u{200B} Hale", Unsafe::OtherPilot),
            ("FC was Marcus_Hale", Unsafe::OtherPilot),
            ("FC was MARCUS-HALE's alt", Unsafe::OtherPilot),
            ("ask silas.", Unsafe::OtherPilot),
        ];
        for (typed, why) in refused {
            assert_eq!(vet(typed, &private), Err(why), "{typed:?}");
            for field in [Field::Insurance, Field::Note] {
                let mut draft = Draft {
                    checked: BTreeSet::from([Field::Hull, field]),
                    ..Default::default()
                };
                match field {
                    Field::Insurance => draft.insurance = typed.to_string(),
                    _ => draft.note = typed.to_string(),
                }
                let out = request(&draft, &facts(&[], &private));
                // The line is left out whole and the pilot is told why.
                assert_eq!(
                    out.text, "Ship replacement request\nShip lost: Rifter",
                    "{typed:?}"
                );
                assert_eq!(out.rejected, vec![(field, why)], "{typed:?}");
                // Nothing of it is kept for storage either, ticked or not.
                draft.checked.clear();
                let kept = draft.storable(&private);
                assert_eq!(
                    (kept.insurance.as_str(), kept.note.as_str()),
                    ("", ""),
                    "{typed:?}"
                );
            }
        }
        // What a pilot may say stays, tidied.
        for (typed, kept) in [
            ("paid 150m,  and/or more", "paid 150m, and/or more"),
            (
                "Lost holding the gate\n\nfor the fleet ",
                "Lost holding the gate\nfor the fleet",
            ),
            (
                "about ~150m; 3 of 4 guns (T2) w/ faction ammo",
                "about ~150m; 3 of 4 guns (T2) w/ faction ammo",
            ),
            ("Silasian tea is not Silas's", "Silasian tea is not Silas's"),
        ] {
            match kept {
                "Silasian tea is not Silas's" => {
                    assert_eq!(vet(typed, &private), Err(Unsafe::OtherPilot));
                    assert_eq!(
                        vet("Silasian tea", &private),
                        Ok("Silasian tea".to_string())
                    );
                }
                _ => assert_eq!(vet(typed, &private).as_deref(), Ok(kept), "{typed:?}"),
            }
        }
        let fine = Draft {
            checked: BTreeSet::from([Field::Note]),
            note: "Lost holding the gate\nfor the fleet".into(),
            ..Default::default()
        };
        assert_eq!(
            request(&fine, &facts(&[], &private)).text,
            "Ship replacement request\nNote: Lost holding the gate for the fleet"
        );
        assert_eq!(fine.storable(&private), fine);
    }

    #[test]
    fn loss_replacement_final_check_replaces_a_private_line_whole() {
        let private = vec!["Marcus Hale".to_string()];
        // The request's own time line passes. A bracketed log stamp, a
        // link or another pilot's name on any line does not.
        let text = "Ship replacement request\n\
                    Time (EVE): 2026.11.28 10:01:00\n\
                    Loss value: 1,234,567,890.12 ISK\n\
                    Note: [ 2026.11.28 10:00:02 ] hello\n\
                    Note: see https://example.invalid/x and more\n\
                    Pilot: marcus   hale";
        let (out, removed) = scrub(text, &private);
        assert_eq!(removed, 3);
        assert_eq!(
            out,
            "Ship replacement request\n\
             Time (EVE): 2026.11.28 10:01:00\n\
             Loss value: 1,234,567,890.12 ISK\n\
             [removed]\n[removed]\n[removed]"
        );
        // A kill report value that names another linked pilot is taken
        // out of the request and counted.
        let fit = vec![("Marcus Hale".to_string(), 1, 0)];
        let draft = Draft {
            checked: BTreeSet::from([Field::Fit]),
            ..Default::default()
        };
        let out = request(&draft, &facts(&fit, &private));
        assert_eq!(out.removed, 1);
        assert!(!out.text.contains("Marcus"), "{}", out.text);
        assert!(out.text.contains("- [removed] x1 (destroyed)"));
        // Large counts are written with separators, never as a digit run.
        let fit = vec![("Tritanium".to_string(), 1_000_000_000, 250_000)];
        let out = request(&draft, &facts(&fit, &[]));
        assert_eq!(out.removed, 0);
        assert!(out
            .text
            .contains("- Tritanium x1,000,250,000 (1,000,000,000 destroyed, 250,000 dropped)"));
    }

    #[test]
    fn loss_replacement_checks_leave_every_catalogue_item_name_alone() {
        let types = crate::names::fitting_types::FittingTypes::load_bundled().unwrap();
        let (mut seen, mut refused) = (0, Vec::new());
        for id in 0..500_000 {
            let Some(item) = types.lookup_by_id(id) else {
                continue;
            };
            seen += 1;
            let tidy = item.name.split_whitespace().collect::<Vec<_>>().join(" ");
            let fine = vet(&item.name, &[]).as_deref() == Ok(tidy.as_str())
                && scrub(&item.name, &[]) == (tidy.clone(), 0)
                && matches!(clean_name(&item.name, true), Named::Kept(name) if name == tidy);
            if !fine {
                refused.push((item.name.clone(), find_unsafe(&tidy, &[], true)));
            }
        }
        assert!(seen > 20_000, "{seen}");
        // One real item carries a number behind a `#`. It reads as an
        // identifier and is shown as an unknown item: unpriced, never
        // mistaken for something else. Nothing else is refused.
        assert_eq!(
            refused,
            [(
                "Address #298 Audio Fragment".to_string(),
                Some(Unsafe::Identifier)
            )]
        );
    }
}
