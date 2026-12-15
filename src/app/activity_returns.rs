//! Activity returns (#701): what a pilot's PvE and harvesting runs earned,
//! with realized cash and unsold loot kept apart, so the loop worth
//! repeating is chosen on money actually received.
//!
//! The rules this module holds:
//! - A run belongs to one pilot. An observed event (a wallet journal line, a
//!   wallet transaction or a mining log line) is only suggested for runs of
//!   the pilot it belongs to whose time window holds it, counts only once
//!   the pilot assigns it, and can be assigned to at most one run. An event
//!   that two of the pilot's runs could hold is never suggested: the pilot
//!   picks the run. A mining log line keeps the occurrence number it got
//!   when it was read, so evicting an identical earlier line from the log
//!   ring never gives it a second identity.
//! - An event without a readable time is never offered; it is counted, per
//!   source, so the gap shows.
//! - A sale inside the run's window is suggested like any event. A sale
//!   after the run ended is only ever a late sale the pilot confirms
//!   explicitly, never part of a bulk count.
//! - Realized cash and unsold loot never add up. A sale takes its units out
//!   of the run's loot acquired by the time of the sale and not taken by a
//!   sale counted before it, oldest first and one for one, adds what the
//!   sale received for those units, and retires the estimate of exactly
//!   those units. A sale that would take nothing is refused rather than
//!   stored for zero credit.
//! - Runs that lost a ship stay in every figure. Open and zero-length runs
//!   have no hourly figure and are listed as such; nothing divides by zero.
//! - Loot without a price is counted as unpriced, never valued at 0 ISK.
//! - Money is hundredths of ISK; hourly figures round half to even.
//!
//! Pure: no egui, database or network.

use std::collections::{BTreeMap, BTreeSet};

use crate::daemon::{LogEvent, LogEventKind};
use crate::esi::models::{WalletJournalItem, WalletTransactionItem};
use crate::mining::ledger::{parse_log_timestamp_to_unix, parse_mining_lines, CyclePart};
use crate::trade_calculator::{cents_share, isk_cents, MAX_CENTS};

pub mod lp;
#[cfg(test)]
mod tests;

/// The longest run the ledger accepts, start to end.
pub const MAX_RUN_SECS: i64 = 7 * 86_400;
/// The most prep or travel time one run may add.
pub const MAX_EXTRA_SECS: i64 = 86_400;
/// The most units one line may carry.
pub const MAX_UNITS: i64 = 1_000_000_000;
/// Below this many rated runs a spread is a sample, not a trend.
pub const TREND_RUNS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Activity {
    Mining,
    Exploration,
    Abyssal,
    CombatDed,
    LpCashOut,
}

impl Activity {
    pub const ALL: [Self; 5] = [
        Self::Mining,
        Self::Exploration,
        Self::Abyssal,
        Self::CombatDed,
        Self::LpCashOut,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Mining => "mining",
            Self::Exploration => "exploration",
            Self::Abyssal => "abyssal",
            Self::CombatDed => "combat_ded",
            Self::LpCashOut => "lp_cash_out",
        }
    }

    pub fn parse(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.key() == key)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Mining => "Mining",
            Self::Exploration => "Exploration",
            Self::Abyssal => "Abyssal",
            Self::CombatDed => "Combat/DED",
            Self::LpCashOut => "LP cash-out",
        }
    }
}

/// One local activity run. Times are Unix seconds, EVE time (UTC). Prep and
/// travel come before `started_at` and count as time spent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub id: i64,
    pub pilot: i64,
    pub activity: Activity,
    pub started_at: i64,
    /// `None` while the run is still going.
    pub ended_at: Option<i64>,
    pub prep_secs: i64,
    pub travel_secs: i64,
    pub note: String,
}

/// How long a run took, prep and travel included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Elapsed {
    /// Still going: there is no end to divide by yet.
    Open,
    /// Ended where it started with no prep or travel.
    Zero,
    Secs(i64),
}

impl Elapsed {
    pub fn secs(self) -> Option<i64> {
        match self {
            Self::Secs(secs) => Some(secs),
            _ => None,
        }
    }
}

impl Run {
    pub fn elapsed(&self) -> Elapsed {
        match self.ended_at {
            None => Elapsed::Open,
            Some(end) => {
                let secs = end
                    .saturating_sub(self.started_at)
                    .saturating_add(self.prep_secs.max(0))
                    .saturating_add(self.travel_secs.max(0));
                if secs > 0 {
                    Elapsed::Secs(secs)
                } else {
                    Elapsed::Zero
                }
            }
        }
    }

    /// Where observed events must fall: from the start of prep and travel
    /// to the end, or to `now` while the run is open.
    pub fn window(&self, now: i64) -> (i64, i64) {
        let start = self
            .started_at
            .saturating_sub(self.prep_secs.max(0))
            .saturating_sub(self.travel_secs.max(0));
        (
            start,
            self.ended_at.unwrap_or_else(|| now.max(self.started_at)),
        )
    }

    fn holds(&self, at: i64, now: i64) -> bool {
        let (start, end) = self.window(now);
        (start..=end).contains(&at)
    }

    pub fn validate(&self) -> Result<(), Refusal> {
        if self.pilot <= 0 || self.started_at <= 0 {
            return Err(Refusal::Invalid);
        }
        if !(0..=MAX_EXTRA_SECS).contains(&self.prep_secs)
            || !(0..=MAX_EXTRA_SECS).contains(&self.travel_secs)
        {
            return Err(Refusal::ExtraTime);
        }
        match self.ended_at {
            Some(end) if end < self.started_at => Err(Refusal::EndsBeforeStart),
            Some(end) if end - self.started_at > MAX_RUN_SECS => Err(Refusal::TooLong),
            _ if self.note.chars().count() > 80 => Err(Refusal::Invalid),
            _ => Ok(()),
        }
    }
}

/// Where an observed event came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    Journal,
    Transaction,
    MiningLog,
}

impl Source {
    pub fn key(self) -> &'static str {
        match self {
            Self::Journal => "journal",
            Self::Transaction => "transaction",
            Self::MiningLog => "mining_log",
        }
    }

    pub fn parse(key: &str) -> Option<Self> {
        [Self::Journal, Self::Transaction, Self::MiningLog]
            .into_iter()
            .find(|s| s.key() == key)
    }
}

/// An observed event, unique per pilot. Journal and transaction ids are
/// ESI's; a mining log line's id is a digest of its own text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventKey {
    pub source: Source,
    pub id: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// Cash received: bounties, rewards, payouts.
    Income,
    /// Cash paid for the run: consumables, fees, purchases.
    Spent,
    /// A ship or pod lost, at the value the pilot states.
    HullLoss,
    /// Items brought back and not sold yet, ore included.
    Loot,
    /// A sale of this run's loot.
    Sale,
    /// Ore lost as residue: units only, never value.
    Residue,
}

impl Kind {
    pub const MANUAL: [Self; 5] = [
        Self::Income,
        Self::Spent,
        Self::HullLoss,
        Self::Loot,
        Self::Sale,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Income => "income",
            Self::Spent => "spent",
            Self::HullLoss => "hull_loss",
            Self::Loot => "loot",
            Self::Sale => "sale",
            Self::Residue => "residue",
        }
    }

    pub fn parse(key: &str) -> Option<Self> {
        Self::MANUAL
            .into_iter()
            .chain([Self::Residue])
            .find(|k| k.key() == key)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Income => "Cash received",
            Self::Spent => "Consumables and fees",
            Self::HullLoss => "Ship or pod lost",
            Self::Loot => "Unsold loot",
            Self::Sale => "Loot sale",
            Self::Residue => "Residue",
        }
    }
}

/// One line of a run: a manual entry, or an assigned observed event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub id: i64,
    pub run: i64,
    pub pilot: i64,
    pub kind: Kind,
    /// Mining lines: base yield, critical bonus or residue.
    pub part: Option<CyclePart>,
    pub event: Option<EventKey>,
    pub at: i64,
    /// Income, Spent and HullLoss: the amount. Sale: what the sale received
    /// for all its units. Zero otherwise.
    pub cents: i64,
    /// Loot, Sale and Residue: the item, or 0 when its name did not resolve.
    pub type_id: i64,
    /// The item name as logged, for ore that did not resolve to a type.
    pub name: String,
    pub units: i64,
    /// Loot: estimated value per unit. `None` is unpriced.
    pub estimate: Option<i64>,
    pub estimated_at: Option<i64>,
}

/// Why the ledger refused a change. Nothing is written when one is returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Invalid,
    ExtraTime,
    EndsBeforeStart,
    TooLong,
    UnknownRun,
    PilotChanged,
    OtherPilot,
    Taken,
    OutsideWindow,
    NoLoot,
    Amount,
    Units,
    UnknownItem,
    ZeroEstimate,
    AssignedOutside,
    LateSale,
}

impl Refusal {
    pub fn label(self) -> &'static str {
        match self {
            Self::Invalid => "Check the run's pilot, start and note",
            Self::ExtraTime => "Prep and travel are 0 to 24 hours each",
            Self::EndsBeforeStart => "A run cannot end before it starts",
            Self::TooLong => "A run is at most 7 days long",
            Self::UnknownRun => "That run no longer exists",
            Self::PilotChanged => "A run keeps the pilot it was made for",
            Self::OtherPilot => "That event belongs to another pilot",
            Self::Taken => "Already counted in a run",
            Self::OutsideWindow => "Outside this run's time window",
            Self::NoLoot => "No unsold loot of that item before this sale",
            Self::Amount => "Enter an amount above 0 ISK",
            Self::Units => "Enter a whole number of units above 0",
            Self::UnknownItem => "No item with that exact name",
            Self::ZeroEstimate => "Leave the estimate blank when the loot has no price",
            Self::AssignedOutside => "Assigned events would fall outside the new times",
            Self::LateSale => "Sold after the run ended · confirm it as a late sale",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ledger {
    pub runs: Vec<Run>,
    pub lines: Vec<Line>,
}

impl Ledger {
    pub fn run(&self, id: i64) -> Option<&Run> {
        self.runs.iter().find(|r| r.id == id)
    }

    pub fn lines_of(&self, run: i64) -> impl Iterator<Item = &Line> {
        self.lines.iter().filter(move |l| l.run == run)
    }

    /// The run an event of this pilot is already counted in.
    pub fn taken(&self, pilot: i64, key: EventKey) -> Option<i64> {
        self.lines
            .iter()
            .find(|l| l.pilot == pilot && l.event == Some(key))
            .map(|l| l.run)
    }

    pub fn retain_pilots(&mut self, roster: &[i64]) {
        self.runs.retain(|r| roster.contains(&r.pilot));
        let runs: BTreeSet<i64> = self.runs.iter().map(|r| r.id).collect();
        self.lines
            .retain(|l| runs.contains(&l.run) && roster.contains(&l.pilot));
    }

    pub fn forget(&mut self, pilot: i64) {
        self.runs.retain(|r| r.pilot != pilot);
        self.lines.retain(|l| l.pilot != pilot);
    }
}

/// Check a new or edited run. An edit keeps its pilot and must still hold
/// every event already assigned to it.
pub fn check_run(ledger: &Ledger, run: &Run, now: i64) -> Result<(), Refusal> {
    run.validate()?;
    let Some(old) = ledger.run(run.id) else {
        return Ok(());
    };
    if old.pilot != run.pilot {
        return Err(Refusal::PilotChanged);
    }
    let (start, _) = run.window(now);
    let outside = ledger.lines_of(run.id).any(|l| {
        l.event.is_some()
            && match l.kind {
                Kind::Sale => l.at < start,
                _ => !run.holds(l.at, now),
            }
    });
    if outside {
        return Err(Refusal::AssignedOutside);
    }
    Ok(())
}

/// An event seen in a pilot's wallet or log, not yet counted anywhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observed {
    pub pilot: i64,
    pub key: EventKey,
    pub at: i64,
    pub kind: Kind,
    pub part: Option<CyclePart>,
    pub cents: i64,
    pub type_id: i64,
    pub name: String,
    pub units: i64,
    pub estimate: Option<i64>,
    /// When the quote behind `estimate` was read, never when it was used.
    pub estimated_at: Option<i64>,
    /// A short plain description, never a raw id or a journal description.
    pub what: &'static str,
}

impl Observed {
    fn line(&self, run: i64) -> Line {
        Line {
            id: 0,
            run,
            pilot: self.pilot,
            kind: self.kind,
            part: self.part,
            event: Some(self.key),
            at: self.at,
            cents: self.cents,
            type_id: self.type_id,
            name: self.name.clone(),
            units: self.units,
            estimate: self.estimate,
            estimated_at: self.estimate.and(self.estimated_at),
        }
    }
}

fn rfc3339(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|t| t.timestamp())
}

fn journal_label(ref_type: &str) -> &'static str {
    match ref_type {
        "bounty_prizes" => "Bounty",
        "ess_escrow_transfer" => "ESS payout",
        "agent_mission_reward" => "Mission reward",
        "agent_mission_time_bonus_reward" => "Mission time bonus",
        "player_donation" => "Donation",
        "corporate_reward_payout" => "Corporation payout",
        "insurance" => "Insurance payout",
        "transaction_tax" => "Sales tax",
        "brokers_fee" => "Broker fee",
        "contract_price" | "contract_reward" => "Contract",
        "lp_store" => "LP store purchase",
        _ => "Wallet entry",
    }
}

/// A journal line as an event. Market lines are left out: the transaction
/// behind them is its own event.
pub fn from_journal(pilot: i64, row: &WalletJournalItem) -> Option<Observed> {
    journal_event(pilot, row).and_then(Result::ok)
}

/// `None` when the row is not an event; `Err` when it is one whose time
/// cannot be read, so it is counted instead of offered.
fn journal_event(pilot: i64, row: &WalletJournalItem) -> Option<Result<Observed, Source>> {
    if row.id <= 0
        || matches!(
            row.ref_type.as_str(),
            "market_transaction" | "market_escrow"
        )
    {
        return None;
    }
    let cents = isk_cents(row.amount)?;
    if cents == 0 {
        return None;
    }
    let cents = cents.checked_abs()?;
    let Some(at) = rfc3339(&row.date) else {
        return Some(Err(Source::Journal));
    };
    Some(Ok(Observed {
        pilot,
        key: EventKey {
            source: Source::Journal,
            id: row.id,
        },
        at,
        kind: if row.amount > 0.0 {
            Kind::Income
        } else {
            Kind::Spent
        },
        part: None,
        cents,
        type_id: 0,
        name: String::new(),
        units: 0,
        estimate: None,
        estimated_at: None,
        what: journal_label(&row.ref_type),
    }))
}

/// A personal wallet transaction as an event: a purchase is money spent, a
/// sale may realize a run's loot.
pub fn from_transaction(pilot: i64, row: &WalletTransactionItem) -> Option<Observed> {
    transaction_event(pilot, row).and_then(Result::ok)
}

fn transaction_event(pilot: i64, row: &WalletTransactionItem) -> Option<Result<Observed, Source>> {
    if row.transaction_id <= 0
        || row.type_id <= 0
        || !row.is_personal
        || !(1..=MAX_UNITS).contains(&row.quantity)
    {
        return None;
    }
    let unit = isk_cents(row.unit_price).filter(|c| *c > 0)?;
    let cents = unit.checked_mul(row.quantity).filter(|c| *c <= MAX_CENTS)?;
    let Some(at) = rfc3339(&row.date) else {
        return Some(Err(Source::Transaction));
    };
    Some(Ok(Observed {
        pilot,
        key: EventKey {
            source: Source::Transaction,
            id: row.transaction_id,
        },
        at,
        kind: if row.is_buy { Kind::Spent } else { Kind::Sale },
        part: None,
        cents,
        type_id: row.type_id,
        name: String::new(),
        units: row.quantity,
        estimate: None,
        estimated_at: None,
        what: if row.is_buy { "Purchase" } else { "Sale" },
    }))
}

/// A stable id for one part of one log line: FNV-1a over its listener,
/// timestamp, text, part, the occurrence number the line got when it was
/// read, and its place among the parts of the same line.
pub fn log_line_id(
    listener: &str,
    timestamp: &str,
    body: &str,
    part: CyclePart,
    occurrence: u32,
    index: u32,
) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let fields = [
        listener.as_bytes(),
        timestamp.as_bytes(),
        body.as_bytes(),
        part.key().as_bytes(),
        &occurrence.to_le_bytes()[..],
        &index.to_le_bytes()[..],
    ];
    for bytes in fields {
        for b in bytes.iter().chain([&0xffu8]) {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    (hash & (i64::MAX as u64)) as i64
}

/// Identical mining lines tracked at once, before older seconds are
/// forgotten. Identical lines share a second, so only recent ones matter.
const LOG_ID_KEYS: usize = 10_000;

/// Occurrence numbers for log lines, given once when a line enters the
/// shell's log ring and kept in step with it. Two identical lines (same
/// listener, second and text) are 0 and 1 for good: the ring dropping the
/// first never renumbers the second, so it cannot be counted twice.
#[derive(Clone, Debug, Default)]
pub struct LogIds {
    counts: BTreeMap<(Option<String>, i64, String), u32>,
    ordinals: std::collections::VecDeque<u32>,
}

impl LogIds {
    fn next(&mut self, event: &LogEvent) -> u32 {
        if event.kind != LogEventKind::Mining {
            return 0;
        }
        let at = event
            .timestamp
            .as_deref()
            .and_then(parse_log_timestamp_to_unix)
            .unwrap_or(i64::MIN);
        if self.counts.len() >= LOG_ID_KEYS {
            let newest = self.counts.keys().map(|k| k.1).max().unwrap_or(at);
            self.counts
                .retain(|k, _| k.1 >= newest.saturating_sub(3_600));
        }
        let count = self
            .counts
            .entry((event.listener.clone(), at, event.body.clone()))
            .or_default();
        let n = *count;
        *count = count.saturating_add(1);
        n
    }

    /// A line entering the ring. Call before it is pushed.
    pub fn ingest(&mut self, event: &LogEvent) {
        let n = self.next(event);
        self.ordinals.push_back(n);
    }

    /// The ring kept its newest `len` lines.
    pub fn trim(&mut self, len: usize) {
        while self.ordinals.len() > len {
            self.ordinals.pop_front();
        }
    }

    /// Occurrence numbers aligned with the ring. Lines placed in the ring
    /// without [`Self::ingest`] (the demo seed) are numbered once, in ring
    /// order, the first time they are seen.
    pub fn align(&mut self, ring: &[LogEvent]) -> Vec<u32> {
        self.trim(ring.len());
        let missing = ring.len() - self.ordinals.len();
        let front: Vec<u32> = ring[..missing].iter().map(|e| self.next(e)).collect();
        for n in front.into_iter().rev() {
            self.ordinals.push_front(n);
        }
        self.ordinals.iter().copied().collect()
    }
}

/// A dated per-unit estimate: what the quote said and when it was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OreQuote {
    pub cents: i64,
    pub at: i64,
}

/// What the shell knows about an ore by its logged name: its type, and a
/// dated estimate per unit from a verified quote.
pub type OreLookup<'a> = &'a dyn Fn(&str) -> (Option<i64>, Option<OreQuote>);

/// This pilot's mining log lines as events, and how many of their mining
/// lines had no readable time. Only lines the pilot's own client wrote
/// (`listener`) are read. Base and critical lines are ore brought back;
/// residue is ore lost, named by the cycle logged before it, known or not.
/// `ordinals` comes from [`LogIds::align`] for the same `events`.
pub fn from_mining_log(
    pilot: i64,
    listener: &str,
    events: &[LogEvent],
    ordinals: &[u32],
    ore: OreLookup<'_>,
) -> (Vec<Observed>, usize) {
    let mut out = Vec::new();
    let mut unreadable = 0usize;
    let mut last_ore: Option<String> = None;
    for (i, event) in events.iter().enumerate() {
        if event.kind != LogEventKind::Mining || event.listener.as_deref() != Some(listener) {
            continue;
        }
        let lines = parse_mining_lines(&event.body);
        if lines.is_empty() {
            continue;
        }
        let stamp = event.timestamp.as_deref().unwrap_or("");
        let at = parse_log_timestamp_to_unix(stamp);
        let occurrence = ordinals.get(i).copied().unwrap_or(0);
        for (index, line) in lines.into_iter().enumerate() {
            let name = match &line.ore {
                Some(name) => name.clone(),
                None => last_ore.clone().unwrap_or_default(),
            };
            if line.part != CyclePart::Residue {
                last_ore = Some(name.clone());
            }
            let Some(at) = at else {
                unreadable += 1;
                continue;
            };
            let (type_id, quote) = if name.is_empty() {
                (None, None)
            } else {
                ore(&name)
            };
            let residue = line.part == CyclePart::Residue;
            let quote = quote.filter(|q| !residue && q.cents > 0);
            out.push(Observed {
                pilot,
                key: EventKey {
                    source: Source::MiningLog,
                    id: log_line_id(
                        listener,
                        stamp,
                        &event.body,
                        line.part,
                        occurrence,
                        index as u32,
                    ),
                },
                at,
                kind: if residue { Kind::Residue } else { Kind::Loot },
                part: Some(line.part),
                cents: 0,
                type_id: type_id.unwrap_or(0),
                name,
                units: line.units,
                estimate: quote.map(|q| q.cents),
                estimated_at: quote.map(|q| q.at),
                what: line.part.label(),
            });
        }
    }
    (out, unreadable)
}

/// Event-shaped rows left out because their time could not be read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unreadable {
    pub journal: usize,
    pub transactions: usize,
    pub mining: usize,
}

impl Unreadable {
    pub fn total(self) -> usize {
        self.journal + self.transactions + self.mining
    }
}

/// Everything one pilot's wallet rows and log lines offer, with the rows
/// left out for an unreadable time counted by source.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observation {
    pub events: Vec<Observed>,
    pub unreadable: Unreadable,
}

pub fn observe(
    pilot: i64,
    wallet: Option<(&[WalletJournalItem], &[WalletTransactionItem])>,
    listener: &str,
    logs: &[LogEvent],
    ordinals: &[u32],
    ore: OreLookup<'_>,
) -> Observation {
    let mut seen = Observation::default();
    if let Some((journal, transactions)) = wallet {
        for row in journal {
            match journal_event(pilot, row) {
                Some(Ok(e)) => seen.events.push(e),
                Some(Err(_)) => seen.unreadable.journal += 1,
                None => {}
            }
        }
        for row in transactions {
            match transaction_event(pilot, row) {
                Some(Ok(e)) => seen.events.push(e),
                Some(Err(_)) => seen.unreadable.transactions += 1,
                None => {}
            }
        }
    }
    let (mined, unreadable) = from_mining_log(pilot, listener, logs, ordinals, ore);
    seen.events.extend(mined);
    seen.unreadable.mining = unreadable;
    seen
}

/// Sales matched against loot, from [`fifo`].
struct Matched<'a> {
    /// Loot left per line, oldest first.
    loot: Vec<(&'a Line, i64)>,
    /// Units each sale took, in the order sales were counted.
    taken: Vec<(&'a Line, i64)>,
    /// The estimate of every unit taken.
    retired: i64,
}

/// Every sale of the run matched against its loot: each sale takes units
/// of its item acquired no later than the sale, oldest first, from what the
/// sales counted before it left. Sales go in the order they were counted,
/// so counting a sale never changes what an earlier one received. Returns
/// the loot left per line, the units each sale took and the estimate of the
/// units taken.
fn fifo<'a>(lines: &[&'a Line]) -> Matched<'a> {
    let mut loot: Vec<(&Line, i64)> = lines
        .iter()
        .filter(|l| l.kind == Kind::Loot)
        .map(|l| (*l, l.units.max(0)))
        .collect();
    loot.sort_by_key(|(l, _)| (l.at, l.id));
    let mut sales: Vec<&Line> = lines
        .iter()
        .filter(|l| l.kind == Kind::Sale)
        .copied()
        .collect();
    // Stable: lines not stored yet (id 0) keep the order they were added.
    sales.sort_by_key(|l| l.id);
    let mut taken = Vec::with_capacity(sales.len());
    let mut retired = 0i64;
    for sale in sales {
        let mut want = sale.units.max(0);
        for (line, left) in loot
            .iter_mut()
            .filter(|(l, _)| l.type_id == sale.type_id && l.at <= sale.at)
        {
            let take = want.min(*left);
            *left -= take;
            want -= take;
            if let Some(estimate) = line.estimate {
                retired = retired.saturating_add(estimate.saturating_mul(take));
            }
        }
        taken.push((sale, sale.units.max(0) - want));
    }
    Matched {
        loot,
        taken,
        retired,
    }
}

/// Units this sale would take from the run's loot, placed among the run's
/// other sales by time.
pub fn sale_match(ledger: &Ledger, run: i64, sale: &Line) -> i64 {
    if sale.type_id <= 0 || sale.units <= 0 {
        return 0;
    }
    let probe = Line {
        id: i64::MAX,
        run,
        ..sale.clone()
    };
    let mut lines: Vec<&Line> = ledger.lines_of(run).collect();
    lines.push(&probe);
    fifo(&lines)
        .taken
        .into_iter()
        .find(|(l, _)| l.id == i64::MAX)
        .map_or(0, |(_, units)| units)
}

/// Whether this run could hold the event: same pilot, inside its window. A
/// sale must also find unsold loot of its item acquired before it.
fn fits(ledger: &Ledger, run: &Run, event: &Observed, now: i64) -> bool {
    if event.pilot != run.pilot || !run.holds(event.at, now) {
        return false;
    }
    event.kind != Kind::Sale || sale_match(ledger, run.id, &event.line(run.id)) > 0
}

/// A sale after the run ended that the run's loot could still supply.
fn fits_late(ledger: &Ledger, run: &Run, event: &Observed, now: i64) -> bool {
    let (_, end) = run.window(now);
    event.pilot == run.pilot
        && event.kind == Kind::Sale
        && run.ended_at.is_some()
        && event.at > end
        && event.at <= now
        && sale_match(ledger, run.id, &event.line(run.id)) > 0
}

/// Is this event the pilot's to confirm for this run alone, do several of
/// the pilot's runs fit it, or is it a sale after the run ended?
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fit {
    Suggested,
    /// Every run that fits, this one included. The pilot must pick.
    Ambiguous(Vec<i64>),
    /// A sale after the run ended: never suggested or counted in bulk, only
    /// confirmed one at a time. Every run whose loot could supply it.
    LateSale(Vec<i64>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub event: Observed,
    pub fit: Fit,
}

/// Events the pilot could assign to this run: the run's own pilot, not
/// counted in any run yet, and inside its window, or a late sale its loot
/// could supply.
pub fn candidates(ledger: &Ledger, observed: &[Observed], run: i64, now: i64) -> Vec<Candidate> {
    let Some(this) = ledger.run(run) else {
        return Vec::new();
    };
    let mut out: Vec<Candidate> = observed
        .iter()
        .filter(|e| ledger.taken(e.pilot, e.key).is_none())
        .filter_map(|e| {
            let fit = if fits(ledger, this, e, now) {
                let runs: Vec<i64> = ledger
                    .runs
                    .iter()
                    .filter(|r| fits(ledger, r, e, now))
                    .map(|r| r.id)
                    .collect();
                if runs.len() > 1 {
                    Fit::Ambiguous(runs)
                } else {
                    Fit::Suggested
                }
            } else if fits_late(ledger, this, e, now) {
                Fit::LateSale(
                    ledger
                        .runs
                        .iter()
                        .filter(|r| fits_late(ledger, r, e, now))
                        .map(|r| r.id)
                        .collect(),
                )
            } else {
                return None;
            };
            Some(Candidate {
                event: e.clone(),
                fit,
            })
        })
        .collect();
    out.sort_by_key(|c| (c.event.at, c.event.key));
    out
}

fn assignable<'a>(ledger: &'a Ledger, event: &Observed, run: i64) -> Result<&'a Run, Refusal> {
    let this = ledger.run(run).ok_or(Refusal::UnknownRun)?;
    if event.pilot != this.pilot {
        return Err(Refusal::OtherPilot);
    }
    if ledger.taken(event.pilot, event.key).is_some() {
        return Err(Refusal::Taken);
    }
    Ok(this)
}

/// The line that counts this event in this run, or why it cannot. A sale
/// after the run ended is refused here: see [`assign_late_sale`].
pub fn assign(ledger: &Ledger, event: &Observed, run: i64, now: i64) -> Result<Line, Refusal> {
    let this = assignable(ledger, event, run)?;
    if fits(ledger, this, event, now) {
        return Ok(event.line(run));
    }
    Err(if fits_late(ledger, this, event, now) {
        Refusal::LateSale
    } else if event.kind == Kind::Sale && this.holds(event.at, now) {
        Refusal::NoLoot
    } else {
        Refusal::OutsideWindow
    })
}

/// A sale after the run ended, confirmed explicitly by the pilot.
pub fn assign_late_sale(
    ledger: &Ledger,
    event: &Observed,
    run: i64,
    now: i64,
) -> Result<Line, Refusal> {
    let this = assignable(ledger, event, run)?;
    if fits_late(ledger, this, event, now) {
        Ok(event.line(run))
    } else if event.kind == Kind::Sale && sale_match(ledger, run, &event.line(run)) == 0 {
        Err(Refusal::NoLoot)
    } else {
        Err(Refusal::OutsideWindow)
    }
}

/// A line the pilot types in. Amounts are positive; loot without an
/// estimate is unpriced, and an estimate of 0 ISK is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manual {
    pub kind: Kind,
    pub cents: i64,
    pub type_id: i64,
    pub units: i64,
    pub estimate: Option<i64>,
    pub at: i64,
}

/// `entry.at` is when the loot was acquired or the money moved; loot must
/// fall inside the run's window, and a sale must take some of the run's
/// loot acquired by then.
pub fn manual_line(ledger: &Ledger, run: i64, entry: &Manual, now: i64) -> Result<Line, Refusal> {
    let this = ledger.run(run).ok_or(Refusal::UnknownRun)?;
    let item = matches!(entry.kind, Kind::Loot | Kind::Sale);
    if item && entry.type_id <= 0 {
        return Err(Refusal::UnknownItem);
    }
    if item && !(1..=MAX_UNITS).contains(&entry.units) {
        return Err(Refusal::Units);
    }
    let amount_needed = !matches!(entry.kind, Kind::Loot);
    if entry.kind == Kind::Residue || (amount_needed && !(1..=MAX_CENTS).contains(&entry.cents)) {
        return Err(Refusal::Amount);
    }
    if entry.kind == Kind::Loot {
        match entry.estimate {
            Some(e) if e <= 0 => return Err(Refusal::ZeroEstimate),
            Some(e) if e.checked_mul(entry.units).is_none_or(|v| v > MAX_CENTS) => {
                return Err(Refusal::Amount)
            }
            _ => {}
        }
    }
    let (start, _) = this.window(now);
    if entry.at > now
        || entry.at < start
        || (entry.kind == Kind::Loot && !this.holds(entry.at, now))
    {
        return Err(Refusal::OutsideWindow);
    }
    let line = Line {
        id: 0,
        run,
        pilot: this.pilot,
        kind: entry.kind,
        part: None,
        event: None,
        at: entry.at,
        cents: if entry.kind == Kind::Loot {
            0
        } else {
            entry.cents
        },
        type_id: if item { entry.type_id } else { 0 },
        name: String::new(),
        units: if item { entry.units } else { 0 },
        estimate: if entry.kind == Kind::Loot {
            entry.estimate
        } else {
            None
        },
        // A typed estimate is the pilot's own, made now.
        estimated_at: entry
            .estimate
            .filter(|_| entry.kind == Kind::Loot)
            .map(|_| now),
    };
    if line.kind == Kind::Sale && sale_match(ledger, run, &line) == 0 {
        return Err(Refusal::NoLoot);
    }
    Ok(line)
}

/// Units by mining part, summed across ores.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MiningUnits {
    pub base: i64,
    pub critical: i64,
    pub residue: i64,
    pub criticals: usize,
}

/// What one run returned. Every figure is built from this run's own lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunReturn {
    pub run: i64,
    pub pilot: i64,
    pub activity: Activity,
    pub income: i64,
    pub spent: i64,
    pub hull_loss: i64,
    /// What sales received for the units they took out of loot.
    pub sales: i64,
    /// `income + sales - spent - hull_loss`: money actually kept.
    pub realized: i64,
    /// Loot still held, at its estimates. Unpriced loot adds nothing here.
    pub unsold: i64,
    /// The estimate of the units sales took out of loot.
    pub retired: i64,
    pub loot_lines: usize,
    pub unpriced_lines: usize,
    pub sold_beyond_loot: i64,
    pub elapsed: Elapsed,
    /// Realized hundredths of ISK per hour, when the run has a length.
    pub per_hour: Option<i64>,
    pub lost: bool,
    pub mining: MiningUnits,
    pub lines: usize,
}

/// `cents × 3600 ÷ secs`, half to even.
pub fn per_hour(cents: i64, secs: i64) -> Option<i64> {
    if secs <= 0 {
        return None;
    }
    let n = i128::from(cents) * 3_600;
    let d = i128::from(secs);
    let q = n.div_euclid(d);
    let r = n.rem_euclid(d);
    let q = match (2 * r).cmp(&d) {
        std::cmp::Ordering::Greater => q + 1,
        std::cmp::Ordering::Equal if q % 2 != 0 => q + 1,
        _ => q,
    };
    i64::try_from(q).ok()
}

fn sum(values: impl Iterator<Item = i64>) -> i64 {
    values.fold(0i64, |a, b| a.saturating_add(b))
}

pub fn run_return(ledger: &Ledger, run: &Run) -> RunReturn {
    let lines: Vec<&Line> = ledger.lines_of(run.id).collect();
    let of = |kind: Kind| lines.iter().filter(move |l| l.kind == kind);
    let income = sum(of(Kind::Income).map(|l| l.cents));
    let spent = sum(of(Kind::Spent).map(|l| l.cents));
    let hull_loss = sum(of(Kind::HullLoss).map(|l| l.cents));

    // Loot left per line, oldest first; each sale takes from loot acquired
    // by its own time, one for one.
    let Matched {
        loot,
        taken,
        retired,
    } = fifo(&lines);
    let (mut sales, mut beyond) = (0i64, 0i64);
    for (sale, matched) in taken {
        beyond = beyond.saturating_add(sale.units.max(0) - matched);
        sales = sales.saturating_add(cents_share(sale.cents, matched, sale.units.max(1)));
    }
    let remaining = loot.iter().filter(|(_, left)| *left > 0);
    let unsold = sum(remaining
        .clone()
        .filter_map(|(l, left)| l.estimate.map(|e| e.saturating_mul(*left))));
    let loot_lines = remaining.clone().count();
    let unpriced_lines = remaining.filter(|(l, _)| l.estimate.is_none()).count();

    let mut mining = MiningUnits::default();
    for line in &lines {
        match line.part {
            Some(CyclePart::Base) => mining.base = mining.base.saturating_add(line.units),
            Some(CyclePart::Critical) => {
                mining.critical = mining.critical.saturating_add(line.units);
                mining.criticals += 1;
            }
            Some(CyclePart::Residue) => mining.residue = mining.residue.saturating_add(line.units),
            None => {}
        }
    }
    let realized = income
        .saturating_add(sales)
        .saturating_sub(spent)
        .saturating_sub(hull_loss);
    let elapsed = run.elapsed();
    RunReturn {
        run: run.id,
        pilot: run.pilot,
        activity: run.activity,
        income,
        spent,
        hull_loss,
        sales,
        realized,
        unsold,
        retired,
        loot_lines,
        unpriced_lines,
        sold_beyond_loot: beyond,
        elapsed,
        per_hour: elapsed.secs().and_then(|secs| per_hour(realized, secs)),
        lost: lines.iter().any(|l| l.kind == Kind::HullLoss),
        mining,
        lines: lines.len(),
    }
}

/// Median, extremes and, from four values on, quartiles of rated runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spread {
    pub runs: usize,
    pub min: i64,
    pub median: i64,
    pub max: i64,
    /// Lower and upper quartile: the medians of each half, the middle
    /// value left out when the count is odd.
    pub quartiles: Option<(i64, i64)>,
}

fn middle(sorted: &[i64]) -> i64 {
    let n = sorted.len();
    if n % 2 == 1 {
        return sorted[n / 2];
    }
    let (a, b) = (i128::from(sorted[n / 2 - 1]), i128::from(sorted[n / 2]));
    let s = a + b;
    let q = s.div_euclid(2);
    // Half to even on an exact .5.
    let q = if s.rem_euclid(2) == 1 && q % 2 != 0 {
        q + 1
    } else {
        q
    };
    q as i64
}

pub fn spread(values: &[i64]) -> Option<Spread> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let quartiles = (n >= 4).then(|| {
        let half = n / 2;
        (middle(&sorted[..half]), middle(&sorted[n - half..]))
    });
    Some(Spread {
        runs: n,
        min: sorted[0],
        median: middle(&sorted),
        max: sorted[n - 1],
        quartiles,
    })
}

/// One activity's runs side by side. `runs` lists every constituent run,
/// so each figure can be traced to the runs behind it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub activity: Activity,
    pub runs: Vec<i64>,
    /// Runs with no hourly figure: still open, or zero length.
    pub unrated: Vec<i64>,
    pub per_hour: Option<Spread>,
    pub realized: i64,
    pub unsold: i64,
    pub spent: i64,
    pub hull_loss: i64,
    pub loss_runs: usize,
    pub loot_lines: usize,
    pub unpriced_lines: usize,
}

impl Summary {
    /// Unpriced loot lines over all unsold loot lines.
    pub fn unpriced_share(&self) -> Option<(usize, usize)> {
        (self.loot_lines > 0).then_some((self.unpriced_lines, self.loot_lines))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Comparison {
    pub runs: Vec<RunReturn>,
    pub activities: Vec<Summary>,
}

/// Every run of the chosen pilots, and one summary per activity they ran,
/// best median hourly return first. Loss runs count like any other.
pub fn compare(ledger: &Ledger, pilots: &BTreeSet<i64>) -> Comparison {
    let mut runs: Vec<&Run> = ledger
        .runs
        .iter()
        .filter(|r| pilots.contains(&r.pilot))
        .collect();
    runs.sort_by_key(|r| (r.started_at, r.id));
    let runs: Vec<RunReturn> = runs.into_iter().map(|r| run_return(ledger, r)).collect();
    let mut activities: Vec<Summary> = Activity::ALL
        .into_iter()
        .filter_map(|activity| {
            let mine: Vec<&RunReturn> = runs.iter().filter(|r| r.activity == activity).collect();
            if mine.is_empty() {
                return None;
            }
            let rated: Vec<i64> = mine.iter().filter_map(|r| r.per_hour).collect();
            Some(Summary {
                activity,
                runs: mine.iter().map(|r| r.run).collect(),
                unrated: mine
                    .iter()
                    .filter(|r| r.per_hour.is_none())
                    .map(|r| r.run)
                    .collect(),
                per_hour: spread(&rated),
                realized: sum(mine.iter().map(|r| r.realized)),
                unsold: sum(mine.iter().map(|r| r.unsold)),
                spent: sum(mine.iter().map(|r| r.spent)),
                hull_loss: sum(mine.iter().map(|r| r.hull_loss)),
                loss_runs: mine.iter().filter(|r| r.lost).count(),
                loot_lines: mine.iter().map(|r| r.loot_lines).sum(),
                unpriced_lines: mine.iter().map(|r| r.unpriced_lines).sum(),
            })
        })
        .collect();
    activities.sort_by(|a, b| {
        let key = |s: &Summary| s.per_hour.map(|p| p.median);
        match (key(a), key(b)) {
            (Some(x), Some(y)) => y.cmp(&x),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
        .then(a.activity.cmp(&b.activity))
    });
    Comparison { runs, activities }
}

/// Parse `YYYY-MM-DD HH:MM:SS` (or `HH:MM`, at the start of the minute) as
/// EVE time (UTC).
pub fn parse_eve_time(text: &str) -> Option<i64> {
    let text = text.trim();
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M"))
        .ok()
        .map(|t| t.and_utc().timestamp())
}

/// To the second, so a saved or edited run keeps exactly the times it had.
pub fn format_eve_time(at: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(at, 0)
        .map_or_else(String::new, |t| t.format("%Y-%m-%d %H:%M:%S").to_string())
}

/// Whole minutes as seconds, 0 to 24 hours.
pub fn parse_minutes(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() {
        return Some(0);
    }
    text.parse::<i64>()
        .ok()
        .filter(|m| (0..=MAX_EXTRA_SECS / 60).contains(m))
        .map(|m| m * 60)
}

/// The run form. Times are text the pilot types, EVE time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunDraft {
    pub editing: Option<i64>,
    pub activity: Activity,
    pub start: String,
    pub end: String,
    pub prep: String,
    pub travel: String,
    pub note: String,
}

impl Default for RunDraft {
    fn default() -> Self {
        Self {
            editing: None,
            activity: Activity::Mining,
            start: String::new(),
            end: String::new(),
            prep: String::new(),
            travel: String::new(),
            note: String::new(),
        }
    }
}

impl RunDraft {
    pub fn of(run: &Run) -> Self {
        Self {
            editing: Some(run.id),
            activity: run.activity,
            start: format_eve_time(run.started_at),
            end: run.ended_at.map(format_eve_time).unwrap_or_default(),
            prep: (run.prep_secs / 60).to_string(),
            travel: (run.travel_secs / 60).to_string(),
            note: run.note.clone(),
        }
    }

    /// The run this form describes, or why it is not one yet.
    pub fn run(&self, pilot: i64) -> Result<Run, &'static str> {
        let started_at =
            parse_eve_time(&self.start).ok_or("Start as YYYY-MM-DD HH:MM:SS, EVE time")?;
        let ended_at = if self.end.trim().is_empty() {
            None
        } else {
            Some(
                parse_eve_time(&self.end)
                    .ok_or("End as YYYY-MM-DD HH:MM:SS, or blank while running")?,
            )
        };
        let prep_secs = parse_minutes(&self.prep).ok_or(Refusal::ExtraTime.label())?;
        let travel_secs = parse_minutes(&self.travel).ok_or(Refusal::ExtraTime.label())?;
        let run = Run {
            id: self.editing.unwrap_or(0),
            pilot,
            activity: self.activity,
            started_at,
            ended_at,
            prep_secs,
            travel_secs,
            note: self.note.trim().to_string(),
        };
        run.validate().map_err(Refusal::label)?;
        Ok(run)
    }
}

/// The manual line form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineDraft {
    pub kind: Kind,
    pub amount: String,
    pub item: String,
    pub units: String,
    pub estimate: String,
    /// When the loot was acquired or the money moved, EVE time. Blank is
    /// the end of the run for loot and now for anything else.
    pub at: String,
}

impl Default for LineDraft {
    fn default() -> Self {
        Self {
            kind: Kind::Income,
            amount: String::new(),
            item: String::new(),
            units: String::new(),
            estimate: String::new(),
            at: String::new(),
        }
    }
}

/// ISK as typed (`1,250.50`) into hundredths. Blank is `None`.
pub fn parse_isk(text: &str) -> Option<Option<i64>> {
    let cleaned: String = text.trim().chars().filter(|c| *c != ',').collect();
    if cleaned.is_empty() {
        return Some(None);
    }
    let value = cleaned.parse::<f64>().ok().filter(|v| v.is_finite())?;
    isk_cents(value).map(Some)
}

/// A pilot request the shell carries out on its next frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    SaveRun(Run),
    DeleteRun(i64),
    Assign {
        run: i64,
        keys: Vec<EventKey>,
    },
    /// One sale after the run ended, confirmed explicitly by the pilot.
    ConfirmLateSale {
        run: i64,
        key: EventKey,
    },
    AddLine {
        run: i64,
        kind: Kind,
        cents: i64,
        item: String,
        units: i64,
        estimate: Option<i64>,
        /// `None` is the form's default: see [`LineDraft::at`].
        at: Option<i64>,
    },
    RemoveLine(i64),
    LoadStore(i64),
    Quote,
}

#[derive(Debug, Default)]
pub struct ActivityState {
    pub ledger: Ledger,
    pub loaded: bool,
    pub open: bool,
    pub action: Option<Action>,
    pub notice: Option<&'static str>,
    pub selected: Option<i64>,
    pub draft: RunDraft,
    pub line: LineDraft,
    pub expanded: Option<Activity>,
    /// Events seen for the selected run's pilot, rebuilt by the shell.
    pub observed: Vec<Observed>,
    /// Rows of that pilot left out because their time could not be read.
    pub unreadable: Unreadable,
    pub observed_for: Option<(i64, u64)>,
    /// Occurrence numbers of the shell's log ring, kept as lines arrive.
    pub log_ids: LogIds,
    /// Which page of candidates is shown, and whether the bulk count's
    /// contents are listed.
    pub page: usize,
    pub preview: bool,
    /// True when the selected run's pilot is not the one whose wallet is
    /// loaded, so only their log lines can be offered.
    pub wallet_elsewhere: bool,
    pub lp: lp::LpState,
    pub(crate) next_local: i64,
}

impl ActivityState {
    pub fn adopt(&mut self, ledger: Ledger) {
        self.ledger = ledger;
        self.loaded = true;
        if self
            .selected
            .is_some_and(|id| self.ledger.run(id).is_none())
        {
            self.selected = None;
        }
    }

    pub fn invalidate(&mut self) {
        self.loaded = false;
        self.observed_for = None;
    }

    /// A pilot picked another run: start its candidates from the top.
    pub fn select(&mut self, run: Option<i64>) {
        if self.selected != run {
            self.page = 0;
            self.preview = false;
        }
        self.selected = run;
    }

    /// Drop everything of a removed pilot.
    pub fn remove(&mut self, pilot: i64) {
        self.ledger.forget(pilot);
        self.observed.retain(|e| e.pilot != pilot);
        self.unreadable = Unreadable::default();
        self.observed_for = None;
        if self
            .selected
            .is_some_and(|id| self.ledger.run(id).is_none())
        {
            self.selected = None;
            self.draft = RunDraft::default();
        }
        self.action = None;
        self.lp.reset_pilot();
        self.loaded = false;
    }

    /// Another active pilot: their runs show, and nothing typed, seen or
    /// requested for the previous pilot carries over.
    pub fn switch_pilot(&mut self) {
        self.selected = None;
        self.draft = RunDraft::default();
        self.line = LineDraft::default();
        self.expanded = None;
        self.observed.clear();
        self.unreadable = Unreadable::default();
        self.observed_for = None;
        self.page = 0;
        self.preview = false;
        self.action = None;
        self.notice = None;
        self.lp.reset_pilot();
    }

    /// Live and demo never share runs, drafts or in-flight requests.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The next id for a run or line kept in memory only (demo mode).
    pub(crate) fn local_id(&mut self) -> i64 {
        self.next_local += 1;
        self.next_local
    }
}
