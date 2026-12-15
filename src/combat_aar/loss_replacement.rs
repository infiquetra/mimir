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
//! 3. Write the reimbursement request from the fields the pilot ticked,
//!    and pass every line of it through [`scrub`] so that a link, a file
//!    path, a token, a bare game identifier, a pasted log line or another
//!    linked pilot's name cannot leave in it.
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
/// What a removed fragment is replaced with in a request.
pub const REMOVED: &str = "[removed]";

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
        }
    }
}

/// A name worth keeping: short, printable, not a bare number, and not a
/// link or a file path.
fn clean_name(raw: &str) -> Option<String> {
    let name = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let bare_number = name
        .chars()
        .all(|c| c.is_ascii_digit() || c == '+' || c == '-');
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
        || bare_number
        || name.contains("://")
        || name.contains('\\')
        || name.starts_with('/')
        || name.starts_with('[')
    {
        return None;
    }
    Some(name)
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
    Some((clean_name(name)?, bay.unwrap_or(Bay::Fitted), copy, units))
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
    #[derive(PartialEq)]
    enum Part {
        Head,
        Parties,
        Destroyed,
        Dropped,
    }
    let mut part = Part::Head;
    let mut at = None;
    let (mut victim, mut hull, mut system) = (None, None, None);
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
        match line.to_ascii_lowercase().as_str() {
            "involved parties:" => {
                part = Part::Parties;
                continue;
            }
            "destroyed items:" => {
                part = Part::Destroyed;
                continue;
            }
            "dropped items:" => {
                part = Part::Dropped;
                continue;
            }
            _ => {}
        }
        match part {
            Part::Head => {
                let Some((key, value)) = line.split_once(':') else {
                    continue;
                };
                let slot = match key.trim().to_ascii_lowercase().as_str() {
                    "victim" => &mut victim,
                    "destroyed" => &mut hull,
                    "system" => &mut system,
                    _ => continue,
                };
                if slot.is_none() {
                    *slot = clean_name(value);
                }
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
        victim: victim.ok_or(ParseError::NoVictim)?,
        hull: hull.ok_or(ParseError::NoHull)?,
        system,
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
    pub apart_seen: Option<i64>,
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
    stock_seen: Option<i64>,
    free_spares: Option<i64>,
) -> Netting {
    let dropped = dropped.max(0);
    let confirmed_apart = recovery.apart.clamp(0, dropped);
    let in_stock = recovery.in_stock.clamp(0, dropped - confirmed_apart);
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
    pub loss_value: Option<&'a str>,
    pub outlay: Option<&'a str>,
    /// Items with no price, named under either money line.
    pub unpriced: &'a [String],
    /// Every linked pilot other than the one who lost the ship.
    pub private_names: &'a [String],
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    pub text: String,
    /// Fragments [`scrub`] took out.
    pub removed: usize,
}

fn stamp_like(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 16
        && bytes.iter().take(16).enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'.',
            10 => *b == b' ',
            13 => *b == b':',
            _ => b.is_ascii_digit(),
        })
}

/// A line lifted from a combat log or a chat log.
fn log_line(line: &str) -> bool {
    let line = line.trim_start();
    let bracketed = line
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .is_some_and(|(inside, _)| stamp_like(inside.trim()));
    let lower = line.to_ascii_lowercase();
    bracketed
        || ["(combat)", "(notify)", "(question)", "(hint)", "(none)"]
            .iter()
            .any(|mark| lower.contains(mark))
}

/// A word that is a link, a file path, a token or a bare identifier.
///
/// A run of eight or more digits is treated as a game identifier:
/// pilots, corporations, stations, systems and kill reports are all
/// numbered that way. Seven would also strike a real item name, which
/// the catalogue test below guards.
fn private_word(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    let bytes = word.as_bytes();
    let link = lower.contains("://") || lower.starts_with("www.");
    let drive = bytes.len() > 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let path = word.contains('\\')
        || drive
        || word.starts_with("~/")
        || (word.starts_with('/') && word[1..].chars().any(char::is_alphanumeric))
        || ["/users/", "/home/", "gamelogs", "chatlogs"]
            .iter()
            .any(|mark| lower.contains(mark));
    let mut run = 0;
    let mut identifier = false;
    for byte in bytes {
        run = if byte.is_ascii_digit() { run + 1 } else { 0 };
        identifier |= run >= 8;
    }
    let opaque = word.len() >= 24
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.=+/".contains(b))
        && bytes.iter().any(u8::is_ascii_alphabetic)
        && bytes.iter().any(u8::is_ascii_digit);
    let token = opaque || (word.len() >= 16 && word.starts_with("eyJ"));
    link || path || identifier || token
}

/// Replace whole-word occurrences of `name`, ignoring ASCII case.
fn strike_name(line: &str, name: &str, removed: &mut usize) -> String {
    let name = name.trim();
    if name.chars().count() < 3 {
        return line.to_string();
    }
    let (hay, needle) = (line.to_ascii_lowercase(), name.to_ascii_lowercase());
    let mut out = String::new();
    let mut from = 0;
    while let Some(found) = hay[from..].find(&needle) {
        let start = from + found;
        let end = start + needle.len();
        let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
        if edge(line[..start].chars().next_back()) && edge(line[end..].chars().next()) {
            out.push_str(&line[from..start]);
            out.push_str(REMOVED);
            *removed += 1;
        } else {
            out.push_str(&line[from..end]);
        }
        from = end;
    }
    out.push_str(&line[from..]);
    out
}

/// Take out of `text` everything a request must never carry: links, file
/// paths, tokens, bare game identifiers, pasted log lines and the names
/// in `private_names`. Returns the cleaned text and how many fragments
/// were replaced with [`REMOVED`].
pub fn scrub(text: &str, private_names: &[String]) -> (String, usize) {
    let mut removed = 0;
    let mut out = Vec::new();
    for raw in text.lines() {
        let line: String = raw
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if log_line(&line) {
            removed += 1;
            out.push(REMOVED.to_string());
            continue;
        }
        let mut line = line;
        for name in private_names {
            line = strike_name(&line, name, &mut removed);
        }
        let words: Vec<&str> = line
            .split_whitespace()
            .map(|word| {
                if private_word(word) {
                    removed += 1;
                    REMOVED
                } else {
                    word
                }
            })
            .collect();
        out.push(words.join(" "));
    }
    (out.join("\n"), removed)
}

fn clip(text: &str) -> String {
    text.chars().take(MAX_NOTE_CHARS).collect()
}

/// Write the request. A field that is not ticked contributes nothing: not
/// its label, not its value. Every line is scrubbed, including the ones
/// built from the kill report, because that text was pasted too.
pub fn request(draft: &Draft, facts: &Facts<'_>) -> Request {
    let has = |field: Field| draft.checked.contains(&field);
    let mut lines: Vec<String> = Vec::new();
    if has(Field::Pilot) {
        lines.push(format!("Pilot: {}", facts.pilot));
    }
    if has(Field::Hull) {
        lines.push(format!("Ship lost: {}", facts.hull));
    }
    if has(Field::Time) {
        lines.push(format!("Time (EVE): {}", facts.time));
    }
    if has(Field::System) {
        lines.push(format!(
            "System: {}",
            facts.system.unwrap_or("not in the kill report")
        ));
    }
    if has(Field::Fit) {
        lines.push("Items lost:".to_string());
        if facts.fit.is_empty() {
            lines.push("- none listed".to_string());
        }
        for (name, destroyed, dropped) in facts.fit {
            lines.push(match (*destroyed, *dropped) {
                (destroyed, 0) => format!("- {name} x{destroyed} (destroyed)"),
                (0, dropped) => format!("- {name} x{dropped} (dropped)"),
                (destroyed, dropped) => format!(
                    "- {name} x{} ({destroyed} destroyed, {dropped} dropped)",
                    destroyed.saturating_add(dropped)
                ),
            });
        }
    }
    let money = has(Field::LossValue) || has(Field::Outlay);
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
    if money && !facts.unpriced.is_empty() {
        lines.push(format!("Not priced: {}", facts.unpriced.join(", ")));
    }
    if has(Field::Insurance) && !draft.insurance.trim().is_empty() {
        lines.push(format!("Insurance: {}", clip(draft.insurance.trim())));
    }
    if has(Field::Note) && !draft.note.trim().is_empty() {
        lines.push(format!("Note: {}", clip(draft.note.trim())));
    }
    if lines.is_empty() {
        return Request::default();
    }
    lines.insert(0, "Ship replacement request".to_string());
    let (text, removed) = scrub(&lines.join("\n"), facts.private_names);
    Request { text, removed }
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
        // A second victim line further down cannot replace the first.
        let twice = REPORT.replace("Security: 0.3", "Victim: Somebody Else");
        assert_eq!(parse_kill_report(&twice).unwrap().victim, "Aria Voss");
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
            "90000001",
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
        let netted = net(4, 2, recovered, Some(100), Some(2));
        assert_eq!(netted.net_to_buy, 2);
        assert_eq!((netted.in_stock, netted.apart, netted.spares), (1, 0, 2));
        // The second drop was never recovered: it changes nothing,
        // whether two, three or twenty units dropped.
        for dropped in [1, 2, 3, 20] {
            assert_eq!(net(4, dropped, recovered, Some(100), Some(2)).net_to_buy, 2);
        }
        // No recovery confirmed at all: the drops are not assumed back.
        assert_eq!(
            net(4, 2, Recovery::default(), Some(100), Some(0)).net_to_buy,
            4
        );
    }

    #[test]
    fn loss_replacement_recovered_unit_in_the_hangar_is_never_subtracted_twice() {
        // The same recovered unit, told two ways. Held apart with one
        // spare in the hangar, or back in the hangar that now counts two.
        let apart = Recovery {
            apart: 1,
            apart_seen: Some(100),
            ..Default::default()
        };
        assert_eq!(net(4, 2, apart, Some(100), Some(1)).net_to_buy, 2);
        // The hangar is read again and now shows two. The unit kept
        // apart may be the second one, so it stops counting until the
        // pilot confirms it again. Three would be an under-buy.
        let reread = net(4, 2, apart, Some(200), Some(2));
        assert_eq!(reread.net_to_buy, 2);
        assert!(reread.apart_lapsed);
        assert_eq!(reread.apart, 0);
        // Confirmed against the new reading, it counts again.
        let again = Recovery {
            apart_seen: Some(200),
            ..apart
        };
        assert_eq!(net(4, 2, again, Some(200), Some(2)).net_to_buy, 1);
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
        let netted = net(4, 2, Recovery::default(), Some(100), None);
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

    fn facts<'a>(fit: &'a [FitLine], unpriced: &'a [String], private: &'a [String]) -> Facts<'a> {
        Facts {
            pilot: "Aria Voss",
            hull: "Rifter",
            time: "2026.11.28 10:01:00",
            system: Some("Tama"),
            fit,
            loss_value: Some("1,250,000.00 ISK"),
            outlay: Some("640,000.00 ISK"),
            unpriced,
            private_names: private,
        }
    }

    #[test]
    fn loss_replacement_request_holds_only_the_ticked_fields() {
        let fit = vec![("Damage Control II".to_string(), 1, 0)];
        let unpriced = vec!["Abyssal Stasis Webifier x1".to_string()];
        let mut draft = Draft {
            insurance: "Platinum cover".into(),
            note: "Canary private note".into(),
            ..Default::default()
        };
        // Nothing ticked: nothing at all, not even a heading.
        assert_eq!(
            request(&draft, &facts(&fit, &unpriced, &[])),
            Request::default()
        );
        // Each field alone brings its own line and no other field's value.
        let values = [
            (Field::Pilot, "Aria Voss"),
            (Field::Hull, "Ship lost: Rifter"),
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
            let text = request(&draft, &facts(&fit, &unpriced, &[])).text;
            for (other, value) in values {
                assert_eq!(
                    text.contains(value),
                    other == field,
                    "{field:?} against {other:?} in {text}"
                );
            }
        }
        draft.checked = Field::ALL.into_iter().collect();
        let all = request(&draft, &facts(&fit, &unpriced, &[]));
        assert_eq!(all.removed, 0);
        assert_eq!(
            all.text,
            "Ship replacement request\n\
             Pilot: Aria Voss\n\
             Ship lost: Rifter\n\
             Time (EVE): 2026.11.28 10:01:00\n\
             System: Tama\n\
             Items lost:\n\
             - Damage Control II x1 (destroyed)\n\
             Loss value: 1,250,000.00 ISK\n\
             Replacement cost now: 640,000.00 ISK\n\
             Not priced: Abyssal Stasis Webifier x1\n\
             Insurance: Platinum cover\n\
             Note: Canary private note"
        );
    }

    #[test]
    fn loss_replacement_request_scrubs_links_paths_tokens_ids_logs_and_other_pilots() {
        let private = vec!["Marcus Hale".to_string(), "Silas Kade".to_string()];
        let draft = Draft {
            checked: Field::ALL.into_iter().collect(),
            insurance: "see https://zkillboard.com/kill/123456789/ or www.example.invalid".into(),
            note: "FC was marcus hale, alt Silas Kade hauled loot\n\
                   [ 2026.11.28 10:00:02 ] (combat) 300 from Artem S3 - Penetrates\n\
                   [ 2026.11.28 10:00:05 ] Aria Voss > need reps\n\
                   log at /Users/aria/Documents/EVE/logs/Gamelogs/20261128_100000.txt\n\
                   or C:\\Users\\aria\\EVE\\logs\\Chatlogs\\Fleet.txt and ~/eve/notes\n\
                   token eyJhbGciOiJSUzI1NiIsImtpZCI6IkpXVC1TaWduYXR1cmUtS2V5In0.payload.sig\n\
                   refresh kX9fQ2mZ7pL4vT8wB1nC6yR3dH5jS0aG\n\
                   pilot id 2112345678 station 60003760 paid 150m"
                .into(),
        };
        let fit = vec![("Damage Control II".to_string(), 1, 0)];
        let out = request(&draft, &facts(&fit, &[], &private));
        for leak in [
            "://",
            "www.",
            "zkillboard",
            "marcus",
            "Marcus",
            "Silas",
            "(combat)",
            "Artem",
            "need reps",
            "/Users",
            "Gamelogs",
            "Chatlogs",
            "C:\\",
            "~/",
            "eyJ",
            "kX9fQ2mZ7pL4vT8wB1nC6yR3dH5jS0aG",
            "2112345678",
            "60003760",
            "123456789",
        ] {
            assert!(!out.text.contains(leak), "{leak} left in:\n{}", out.text);
        }
        // What the pilot may say stays.
        assert!(out.text.contains("paid 150m"));
        assert!(out.text.contains("Pilot: Aria Voss"));
        assert!(out.text.contains(REMOVED));
        assert!(out.removed >= 12, "{}", out.removed);
    }

    #[test]
    fn loss_replacement_scrub_strikes_names_on_word_edges_only() {
        let private = vec!["Ari".to_string(), "Jo".to_string()];
        let (text, removed) = scrub("Ari met Aria and ari's friend Jo", &private);
        assert_eq!(text, "[removed] met Aria and [removed]'s friend Jo");
        assert_eq!(removed, 2);
    }

    #[test]
    fn loss_replacement_scrub_leaves_every_catalogue_item_name_alone() {
        let types = crate::names::fitting_types::FittingTypes::load_bundled().unwrap();
        let mut seen = 0;
        for id in 0..500_000 {
            let Some(item) = types.lookup_by_id(id) else {
                continue;
            };
            seen += 1;
            let (text, removed) = scrub(&item.name, &[]);
            assert_eq!(removed, 0, "{}", item.name);
            assert_eq!(
                text,
                item.name.split_whitespace().collect::<Vec<_>>().join(" ")
            );
        }
        assert!(seen > 20_000, "{seen}");
    }

    #[test]
    fn loss_replacement_scrub_leaves_money_and_times_alone() {
        let text = "Loss value: 1,234,567,890.12 ISK at 2026.11.28 10:01:00, about 1.2b";
        assert_eq!(scrub(text, &[]), (text.to_string(), 0));
    }
}
