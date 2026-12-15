//! Realized trading profit and fee-aware repricing (#691).
//!
//! Lot policy: FIFO per pilot. A purchase opens a lot for the pilot who
//! bought it, and a sale consumes that pilot's oldest open lot of the same
//! item first. Lots never pool across pilots. A move a pilot records
//! explicitly hands the source pilot's oldest lots to the receiving pilot
//! at their original cost, just before the sale it backs, and only as many
//! units as that sale still lacks at that moment. Units sold with no lot
//! behind them are unmatched: their cash and named fees are reported on
//! their own and never earn profit at a zero cost.
//!
//! Fees count against a trade only when the wallet journal names that
//! transaction. A named fee on a purchase raises that lot's cost; on a sale
//! it reduces that sale's profit. Lines that name no transaction, name one
//! that is not stored, or name a corporation trade each stay in their own
//! bucket. Corporation-wallet trades are left out.
//!
//! History gaps: when a refresh could not reach back to the stored history,
//! lots bought before the gap are set aside and never back a later sale,
//! because the missing rows may have sold them.
//!
//! Rounding: hundredths of ISK, ties to even ([`ROUNDING_POLICY`]). Splitting
//! a lot or a fee across units uses [`cents_share`], so the parts always add
//! back to the whole.
//!
//! The functions here are pure: no egui, network or database. They run at
//! render cadence and log nothing; state changes log.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use super::state::AppState;
use crate::esi::models::{CharacterOrder, RegionalOrder};
use crate::industry_dag::make_vs_buy::station_fill;
pub use crate::storage::trade_reconciliation::{Fee, FeeKind, Fill, Gap, Ledger, Transfer};
pub use crate::trade_calculator::ROUNDING_POLICY;
use crate::trade_calculator::{
    cents_share, isk_cents, outbid, sales_tax_cents, tick_down, tick_up, undercut, SaleFees,
    MAX_CENTS,
};

pub const LOT_POLICY: &str = "FIFO per pilot · the oldest purchase lot sells first";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FeeSplit {
    pub tax: i64,
    pub broker: i64,
}

impl FeeSplit {
    pub fn total(self) -> i64 {
        self.tax.saturating_add(self.broker)
    }

    pub fn get(self, kind: FeeKind) -> i64 {
        match kind {
            FeeKind::SalesTax => self.tax,
            FeeKind::Broker => self.broker,
        }
    }

    fn add(&mut self, kind: FeeKind, cents: i64) {
        let slot = match kind {
            FeeKind::SalesTax => &mut self.tax,
            FeeKind::Broker => &mut self.broker,
        };
        *slot = slot.saturating_add(cents);
    }

    fn plus(self, other: Self) -> Self {
        Self {
            tax: self.tax.saturating_add(other.tax),
            broker: self.broker.saturating_add(other.broker),
        }
    }

    fn share(self, part: i64, whole: i64) -> Self {
        Self {
            tax: cents_share(self.tax, part, whole),
            broker: cents_share(self.broker, part, whole),
        }
    }

    fn minus(self, other: Self) -> Self {
        Self {
            tax: self.tax - other.tax,
            broker: self.broker - other.broker,
        }
    }
}

/// Units still held at their purchase cost. `bought_by` differs from
/// `owner` only after a recorded move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lot {
    pub owner: i64,
    pub bought_by: i64,
    pub fill: i64,
    pub at: i64,
    pub type_id: i64,
    pub units: i64,
    pub cost: i64,
}

/// One sale, split into the units a lot stood behind and those it did not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sale {
    pub owner: i64,
    pub id: i64,
    pub at: i64,
    pub type_id: i64,
    pub units: i64,
    pub unit_cents: i64,
    pub matched: i64,
    /// Cash received for the matched units.
    pub proceeds: i64,
    /// FIFO cost recovered by the matched units.
    pub cost: i64,
    /// Named fees on the matched units.
    pub fees: FeeSplit,
    pub unmatched_cash: i64,
    /// Named fees on the unmatched units, kept out of realized profit.
    pub unmatched_fees: FeeSplit,
    /// Units other pilots held of this item when the sale went unmatched:
    /// what an explicit move could cover.
    pub cover: Vec<(i64, i64)>,
    /// Some units went unmatched while lots bought before a history gap
    /// were set aside: a missing row, not a missing purchase, may explain it.
    pub after_gap: bool,
}

impl Sale {
    pub fn unmatched(&self) -> i64 {
        self.units - self.matched
    }

    pub fn profit(&self) -> i64 {
        self.proceeds - self.cost - self.fees.total()
    }
}

/// A recorded move and how many of its units it really covered: no more
/// than the source pilot held, nor than the sale still lacked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Move {
    pub transfer: Transfer,
    pub covered: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub sales: Vec<Sale>,
    pub open: Vec<Lot>,
    /// Lots bought before a gap in their pilot's stored history. Sales after
    /// the gap never use them.
    pub set_aside: Vec<Lot>,
    /// Each history gap with the units it set aside, in time order.
    pub gaps: Vec<(Gap, i64)>,
    /// Fee lines that name no transaction, such as listing and relist fees.
    pub unnamed: Vec<Fee>,
    /// Fee lines that name a transaction this device has not stored.
    pub missing: Vec<Fee>,
    /// Fee lines that name a corporation-wallet trade.
    pub excluded: Vec<Fee>,
    pub moves: Vec<Move>,
    pub corporation: usize,
    pub since: Option<i64>,
}

/// Fee lines in one bucket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bucket {
    pub fees: FeeSplit,
    pub lines: usize,
}

impl Bucket {
    fn add(&mut self, fee: &Fee) {
        self.fees.add(fee.kind, fee.cents);
        self.lines += 1;
    }
}

/// Selected pilots' figures. Realized profit counts matched units only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub received: i64,
    pub recovered: i64,
    pub fees: FeeSplit,
    pub matched_sales: usize,
    pub unmatched_sales: usize,
    pub unmatched_units: i64,
    pub unmatched_cash: i64,
    pub unmatched_fees: FeeSplit,
    /// Unmatched sales that came after a history gap.
    pub gap_sales: usize,
    pub unnamed: Bucket,
    pub missing: Bucket,
    pub excluded: Bucket,
    pub open_units: i64,
    pub open_cost: i64,
    pub set_aside_units: i64,
}

impl Totals {
    pub fn realized(&self) -> i64 {
        self.received - self.recovered - self.fees.total()
    }
}

impl Report {
    pub fn totals(&self, pilots: &BTreeSet<i64>) -> Totals {
        let mut t = Totals::default();
        for s in self.sales.iter().filter(|s| pilots.contains(&s.owner)) {
            if s.matched > 0 {
                t.matched_sales += 1;
                t.received = t.received.saturating_add(s.proceeds);
                t.recovered = t.recovered.saturating_add(s.cost);
                t.fees = t.fees.plus(s.fees);
            }
            t.unmatched_fees = t.unmatched_fees.plus(s.unmatched_fees);
            if s.unmatched() > 0 {
                t.unmatched_sales += 1;
                t.unmatched_units = t.unmatched_units.saturating_add(s.unmatched());
                t.unmatched_cash = t.unmatched_cash.saturating_add(s.unmatched_cash);
                t.gap_sales += usize::from(s.after_gap);
            }
        }
        let mine = |f: &&Fee| pilots.contains(&f.owner);
        self.unnamed
            .iter()
            .filter(mine)
            .for_each(|f| t.unnamed.add(f));
        self.missing
            .iter()
            .filter(mine)
            .for_each(|f| t.missing.add(f));
        self.excluded
            .iter()
            .filter(mine)
            .for_each(|f| t.excluded.add(f));
        for lot in self.open.iter().filter(|l| pilots.contains(&l.owner)) {
            t.open_units = t.open_units.saturating_add(lot.units);
            t.open_cost = t.open_cost.saturating_add(lot.cost);
        }
        for lot in self.set_aside.iter().filter(|l| pilots.contains(&l.owner)) {
            t.set_aside_units = t.set_aside_units.saturating_add(lot.units);
        }
        t
    }

    /// Open lots of one pilot's item, oldest first.
    pub fn lots(&self, owner: i64, type_id: i64) -> impl Iterator<Item = &Lot> {
        self.open
            .iter()
            .filter(move |l| l.owner == owner && l.type_id == type_id)
    }
}

fn insert(queue: &mut VecDeque<Lot>, lot: Lot) {
    let at = queue.partition_point(|l| (l.at, l.fill) <= (lot.at, lot.fill));
    queue.insert(at, lot);
}

fn units_in(queue: Option<&VecDeque<Lot>>) -> i64 {
    queue.map_or(0, |q| q.iter().map(|l| l.units).sum())
}

/// Take up to `units` from the front of a FIFO queue. A lot split in two
/// keeps exactly its cost between the two parts.
fn take(queue: &mut VecDeque<Lot>, mut units: i64) -> Vec<Lot> {
    let mut taken = Vec::new();
    while units > 0 {
        let Some(front) = queue.front_mut() else {
            break;
        };
        if front.units <= units {
            units -= front.units;
            taken.extend(queue.pop_front());
        } else {
            let cost = cents_share(front.cost, units, front.units);
            taken.push(Lot {
                units,
                cost,
                ..front.clone()
            });
            front.units -= units;
            front.cost -= cost;
            units = 0;
        }
    }
    taken
}

enum Event<'a> {
    Gap(&'a Gap),
    Move(&'a Transfer),
    Fill(&'a Fill),
}

/// Match every pilot's sales against their own purchase lots.
///
/// Replay-safe: a fill, fee line, move or gap that appears twice counts
/// once. Events run in time order. At a history gap the pilot's open lots
/// are set aside; a recorded move runs just before the sale it backs and is
/// checked again on every run against what that sale still lacks and what
/// the source pilot holds, so undoing an earlier move or removing a pilot
/// never leaves a move absorbing units no sale needs.
pub fn reconcile(ledger: &Ledger) -> Report {
    let fills: BTreeMap<(i64, i64), &Fill> = ledger
        .fills
        .iter()
        .filter(|f| f.units > 0 && f.unit_cents > 0)
        .map(|f| ((f.owner, f.id), f))
        .collect();
    let fees: BTreeMap<(i64, i64), &Fee> =
        ledger.fees.iter().map(|f| ((f.owner, f.id), f)).collect();
    let transfers: BTreeMap<i64, &Transfer> = ledger
        .transfers
        .iter()
        .filter(|t| t.from != t.to && t.units > 0)
        .map(|t| (t.id, t))
        .collect();
    let gaps: BTreeMap<(i64, i64, i64), &Gap> = ledger
        .gaps
        .iter()
        .map(|g| ((g.owner, g.after_at, g.after_id), g))
        .collect();
    let mut report = Report::default();
    let mut named: BTreeMap<(i64, i64), FeeSplit> = BTreeMap::new();
    for fee in fees.values() {
        match fee.trade.map(|id| fills.get(&(fee.owner, id))) {
            None => report.unnamed.push((*fee).clone()),
            Some(None) => report.missing.push((*fee).clone()),
            Some(Some(f)) if !f.personal => report.excluded.push((*fee).clone()),
            Some(Some(f)) => named
                .entry((f.owner, f.id))
                .or_default()
                .add(fee.kind, fee.cents),
        }
    }
    // Order: a gap first, then the moves backing a sale, then the fill.
    let mut events: Vec<((i64, i64, u8, i64), Event<'_>)> = Vec::new();
    for g in gaps.values() {
        events.push(((g.before_at, g.before_id, 0, g.owner), Event::Gap(g)));
    }
    for t in transfers.values() {
        let (at, id) = fills
            .get(&(t.to, t.sale))
            .map_or((t.at, t.sale), |s| (s.at, s.id));
        events.push(((at, id, 1, t.id), Event::Move(t)));
    }
    for f in fills.values() {
        events.push(((f.at, f.id, 2, 0), Event::Fill(f)));
    }
    events.sort_by_key(|(key, _)| *key);
    let mut lots: BTreeMap<(i64, i64), VecDeque<Lot>> = BTreeMap::new();
    let mut aside: BTreeMap<(i64, i64), i64> = BTreeMap::new();
    for (_, event) in events {
        match event {
            Event::Gap(g) => {
                let mut total = 0;
                for (key, queue) in lots.range_mut((g.owner, i64::MIN)..=(g.owner, i64::MAX)) {
                    let units = units_in(Some(&*queue));
                    if units > 0 {
                        *aside.entry(*key).or_default() += units;
                        total += units;
                    }
                    report.set_aside.extend(queue.drain(..));
                }
                report.gaps.push((*g, total));
            }
            Event::Fill(f) if !f.personal => report.corporation += 1,
            Event::Fill(f) if f.buy => {
                let fees = named.get(&(f.owner, f.id)).copied().unwrap_or_default();
                let lot = Lot {
                    owner: f.owner,
                    bought_by: f.owner,
                    fill: f.id,
                    at: f.at,
                    type_id: f.type_id,
                    units: f.units,
                    cost: f.gross().saturating_add(fees.total()),
                };
                insert(lots.entry((f.owner, f.type_id)).or_default(), lot);
            }
            Event::Fill(f) => {
                let fees = named.get(&(f.owner, f.id)).copied().unwrap_or_default();
                let taken = take(lots.entry((f.owner, f.type_id)).or_default(), f.units);
                let matched: i64 = taken.iter().map(|l| l.units).sum();
                let cost = taken
                    .iter()
                    .fold(0_i64, |sum, l| sum.saturating_add(l.cost));
                let matched_fees = fees.share(matched, f.units);
                let proceeds = f.unit_cents.saturating_mul(matched);
                let short = matched < f.units;
                let cover = if short {
                    lots.iter()
                        .filter(|((owner, kind), _)| *owner != f.owner && *kind == f.type_id)
                        .map(|((owner, _), queue)| (*owner, units_in(Some(queue))))
                        .filter(|(_, units)| *units > 0)
                        .collect()
                } else {
                    Vec::new()
                };
                report.sales.push(Sale {
                    owner: f.owner,
                    id: f.id,
                    at: f.at,
                    type_id: f.type_id,
                    units: f.units,
                    unit_cents: f.unit_cents,
                    matched,
                    proceeds,
                    cost,
                    fees: matched_fees,
                    unmatched_cash: f.gross() - proceeds,
                    unmatched_fees: fees.minus(matched_fees),
                    cover,
                    after_gap: short && aside.get(&(f.owner, f.type_id)).is_some_and(|u| *u > 0),
                });
            }
            Event::Move(t) => {
                // What the backed sale still lacks right now: its units less
                // what the receiving pilot already holds of that item.
                let need = fills
                    .get(&(t.to, t.sale))
                    .filter(|s| s.personal && !s.buy && s.type_id == t.type_id)
                    .map_or(0, |s| {
                        (s.units - units_in(lots.get(&(t.to, t.type_id)))).max(0)
                    });
                let taken = take(
                    lots.entry((t.from, t.type_id)).or_default(),
                    t.units.min(need),
                );
                let covered = taken.iter().map(|l| l.units).sum();
                let queue = lots.entry((t.to, t.type_id)).or_default();
                for mut lot in taken {
                    lot.owner = t.to;
                    insert(queue, lot);
                }
                report.moves.push(Move {
                    transfer: t.clone(),
                    covered,
                });
            }
        }
    }
    report.open = lots
        .into_values()
        .flatten()
        .filter(|l| l.units > 0)
        .collect();
    report.set_aside.retain(|l| l.units > 0);
    report.since = fills.values().map(|f| f.at).min();
    report
}

/// The move a pilot asked for, if the current report still allows exactly
/// that many units: no more than the sale lacks and the source pilot held.
/// `None` means no change: the figures moved since the pilot clicked.
pub fn cover_move(report: &Report, from: i64, to: i64, sale: i64, units: i64) -> Option<Transfer> {
    let s = report
        .sales
        .iter()
        .find(|s| s.owner == to && s.id == sale)?;
    let held = s.cover.iter().find(|(p, _)| *p == from)?.1;
    (from != to && units > 0 && units <= s.unmatched().min(held)).then_some(Transfer {
        id: 0,
        from,
        to,
        type_id: s.type_id,
        units,
        sale,
        at: s.at,
    })
}

/// What one open order could do now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// One tick past the best competitor still makes money after the
    /// modification fee. Only these are ranked.
    Worth(Reprice),
    /// Suppressed: the move loses money once the modification fee is paid.
    Loses(Reprice),
    /// Suppressed: the current book here could not absorb the order's
    /// remaining units ([`Reprice::depth`] of them).
    Thin(Reprice),
    /// A sell order with too little purchase history behind it to know
    /// whether the move loses money.
    NoCostBasis(Reprice),
    /// A buy order with no competing ask here to resell into.
    NoExit(Reprice),
    AlreadyBest {
        competing: i64,
    },
    NoCompetition,
    NoBook,
    StaleBook,
    Expired,
    Corporation,
}

/// A move one tick past the best competing order at the same station.
/// Prices and fees are in cents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reprice {
    pub price: i64,
    pub best: i64,
    pub best_units: i64,
    /// Competing units that fill before this order at its current price.
    pub ahead: i64,
    pub competing: i64,
    /// EVE's fee for modifying the order to `price`: the discounted
    /// commission on the new order value plus the full commission on any
    /// increase in order value, at least 100 ISK.
    pub relist_fee: i64,
    /// Units of the order the current opposite side of the book here could
    /// take now (bids for a sell order, asks for a buy order), counting only
    /// unexpired orders whose minimum volume this order can meet.
    pub depth: i64,
    /// The worst valid price (four significant figures) at which the move
    /// still breaks even after its modification fee.
    pub break_even: Option<i64>,
    /// Net after every fee if the remaining units fill at the new price,
    /// less their cost: FIFO lots for a sell order, the new bid for a buy
    /// order resold at the station's lowest competing ask.
    pub impact: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub order_id: i64,
    pub type_id: i64,
    pub location: i64,
    pub buy: bool,
    pub price: i64,
    pub remaining: i64,
    pub idle: Option<i64>,
    pub expires_in: Option<i64>,
    pub verdict: Verdict,
}

impl Candidate {
    pub fn ranked(&self) -> bool {
        matches!(self.verdict, Verdict::Worth(_))
    }
}

/// The public book for one item and whether its coverage is current and
/// every page arrived.
#[derive(Clone, Copy, Debug)]
pub struct BookView<'a> {
    pub type_id: i64,
    pub orders: &'a [RegionalOrder],
    pub current: bool,
}

fn rfc3339(date: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(date)
        .ok()
        .map(|t| t.timestamp())
}

/// Seconds until an order issued at `issued` for `days` expires.
fn expires_in(issued: &str, days: i64, now: i64) -> Option<i64> {
    rfc3339(issued).map(|at| at.saturating_add(days.max(0).saturating_mul(86_400)) - now)
}

/// A rival order that is still on the market: unexpired by its own issue
/// date and duration, with units left at a real price. An order whose
/// issue date cannot be read is not counted.
fn rival_current(c: &RegionalOrder, now: i64) -> bool {
    c.volume_remain > 0
        && c.price.is_finite()
        && c.price > 0.0
        && expires_in(&c.issued, c.duration, now).is_some_and(|left| left > 0)
}

fn checked_gross(price: i64, units: i64) -> Option<i64> {
    price
        .checked_mul(units)
        .filter(|g| *g > 0 && *g <= MAX_CENTS)
}

/// What a sell order at `old` nets once moved to `price` per unit: gross
/// less sales tax and the fee to modify it.
fn sell_net(fees: SaleFees, old: i64, price: i64, units: i64) -> Option<i64> {
    let gross = checked_gross(price, units)?;
    let tax = sales_tax_cents(gross, fees.accounting_level);
    Some(gross - tax - fees.modify_fee_cents(checked_gross(old, units)?, gross)?)
}

/// What a buy order at `old` makes once moved to `price` per unit, filled,
/// and resold at `exit` as a posted sell order: resale less its sales tax
/// and broker fee, less the purchase and the fee to modify the bid.
fn buy_net(fees: SaleFees, old: i64, price: i64, exit: i64, units: i64) -> Option<i64> {
    let cost = checked_gross(price, units)?;
    let resale = checked_gross(exit, units)?;
    let net =
        resale - sales_tax_cents(resale, fees.accounting_level) - fees.listing_fee_cents(resale)?;
    Some(net - cost - fees.modify_fee_cents(checked_gross(old, units)?, cost)?)
}

/// The lowest (sell) or highest (buy) valid price at which `net` stays at
/// or above zero. `net` is monotonic in the price. The search finds the
/// exact cent, then moves to the nearest valid four-significant-figure
/// price on the safe side so the result can be placed in the client.
fn break_even(units: i64, sell: bool, net: impl Fn(i64) -> Option<i64>) -> Option<i64> {
    let ok = |p| net(p).is_some_and(|n| n >= 0);
    let (mut lo, mut hi) = (1_i64, (MAX_CENTS / units.max(1)).max(1));
    if sell {
        if !ok(hi) {
            return None;
        }
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if ok(mid) {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        tick_up(lo).filter(|p| ok(*p))
    } else {
        if !ok(lo) {
            return None;
        }
        while lo < hi {
            let mid = lo + (hi - lo + 1) / 2;
            if ok(mid) {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        tick_down(lo).filter(|p| ok(*p))
    }
}

/// A personal order that has not expired: the only kind that holds a
/// pilot's units for sale or may be repriced.
fn open_personal(o: &CharacterOrder, now: i64) -> bool {
    !o.is_corporation && expires_in(&o.issued, o.duration, now).is_none_or(|left| left > 0)
}

/// FIFO cost of each personal sell order's remaining units. Orders of one
/// item take the pilot's open lots in turn, the cheapest order first, so two
/// orders never claim the same units. Corporation and expired orders hold
/// none of the pilot's lots and are skipped before any lot is assigned.
/// Missing when the lots run out.
fn sell_basis(
    owner: i64,
    orders: &[&CharacterOrder],
    report: &Report,
    now: i64,
) -> BTreeMap<i64, i64> {
    let mut sells: Vec<&&CharacterOrder> = orders
        .iter()
        .filter(|o| !o.is_buy_order && open_personal(o, now))
        .collect();
    sells.sort_by(|a, b| {
        a.price
            .total_cmp(&b.price)
            .then(a.order_id.cmp(&b.order_id))
    });
    let mut queues: BTreeMap<i64, VecDeque<Lot>> = BTreeMap::new();
    let mut basis = BTreeMap::new();
    for order in sells {
        let queue = queues
            .entry(order.type_id)
            .or_insert_with(|| report.lots(owner, order.type_id).cloned().collect());
        let taken = take(queue, order.volume_remain);
        let units: i64 = taken.iter().map(|l| l.units).sum();
        if units == order.volume_remain {
            basis.insert(
                order.order_id,
                taken
                    .iter()
                    .fold(0_i64, |sum, l| sum.saturating_add(l.cost)),
            );
        }
    }
    basis
}

/// Rank one pilot's open orders by whether moving one price tick past the
/// best competing order at the same station is worth its modification fee.
///
/// Only [`Verdict::Worth`] candidates are ranked: by net after-fee impact,
/// then the longest idle, then the soonest expiry. A stale or incomplete
/// book, an item with no loaded book, no competition, a book too thin to
/// take the order's remaining units, or a move that loses money after the
/// modification fee is never ranked. Expired rival orders never count.
pub fn repricing(
    owner: i64,
    orders: &[CharacterOrder],
    book: Option<BookView<'_>>,
    report: &Report,
    fees: SaleFees,
    now: i64,
) -> Vec<Candidate> {
    let live: Vec<&CharacterOrder> = orders
        .iter()
        .filter(|o| o.type_id > 0 && o.volume_remain > 0)
        .collect();
    let own: BTreeSet<i64> = orders.iter().map(|o| o.order_id).collect();
    let rivals: Vec<RegionalOrder> = book
        .map(|b| {
            b.orders
                .iter()
                .filter(|c| {
                    c.type_id == b.type_id && !own.contains(&c.order_id) && rival_current(c, now)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let basis = sell_basis(owner, &live, report, now);
    let mut out: Vec<Candidate> = live
        .iter()
        .filter_map(|o| {
            let price = isk_cents(o.price).filter(|p| *p > 0)?;
            let issued = rfc3339(&o.issued);
            let expires_in = expires_in(&o.issued, o.duration, now);
            let verdict = verdict(
                o,
                price,
                expires_in,
                book,
                &rivals,
                basis.get(&o.order_id).copied(),
                fees,
            );
            Some(Candidate {
                order_id: o.order_id,
                type_id: o.type_id,
                location: o.location_id,
                buy: o.is_buy_order,
                price,
                remaining: o.volume_remain,
                idle: issued.map(|at| now - at),
                expires_in,
                verdict,
            })
        })
        .collect();
    out.sort_by(|a, b| match (&a.verdict, &b.verdict) {
        (Verdict::Worth(x), Verdict::Worth(y)) => y
            .impact
            .cmp(&x.impact)
            .then(b.idle.unwrap_or(i64::MIN).cmp(&a.idle.unwrap_or(i64::MIN)))
            .then(
                a.expires_in
                    .unwrap_or(i64::MAX)
                    .cmp(&b.expires_in.unwrap_or(i64::MAX)),
            )
            .then(a.order_id.cmp(&b.order_id)),
        _ => b
            .ranked()
            .cmp(&a.ranked())
            .then(a.order_id.cmp(&b.order_id)),
    });
    out
}

fn verdict(
    o: &CharacterOrder,
    price: i64,
    expires_in: Option<i64>,
    book: Option<BookView<'_>>,
    rivals: &[RegionalOrder],
    basis: Option<i64>,
    fees: SaleFees,
) -> Verdict {
    if o.is_corporation {
        return Verdict::Corporation;
    }
    if expires_in.is_some_and(|left| left <= 0) {
        return Verdict::Expired;
    }
    if book.filter(|b| b.type_id == o.type_id).is_none() {
        return Verdict::NoBook;
    }
    if book.is_some_and(|b| !b.current) {
        return Verdict::StaleBook;
    }
    let side = |buy: bool| {
        rivals
            .iter()
            .filter(move |c| c.location_id == o.location_id && c.is_buy_order == buy)
            .filter_map(|c| Some((isk_cents(c.price).filter(|p| *p > 0)?, c.volume_remain)))
    };
    let competing: Vec<(i64, i64)> = side(o.is_buy_order).collect();
    if competing.is_empty() {
        return Verdict::NoCompetition;
    }
    let units = |pred: &dyn Fn(i64) -> bool| -> i64 {
        competing
            .iter()
            .filter(|(p, _)| pred(*p))
            .map(|(_, u)| *u)
            .fold(0, i64::saturating_add)
    };
    let all = units(&|_| true);
    let n = o.volume_remain;
    // Executable depth on the side this order would trade against: bids
    // for a sell order, asks for a buy order (station_fill rules: one
    // station, best price first, minimum volumes checked).
    let depth = station_fill(rivals, o.location_id, o.type_id, n, !o.is_buy_order).filled;
    let fee = |new: i64| {
        checked_gross(price, n)
            .zip(checked_gross(new, n))
            .and_then(|(old, new)| fees.modify_fee_cents(old, new))
            .unwrap_or(0)
    };
    if o.is_buy_order {
        let best = competing.iter().map(|(p, _)| *p).max().unwrap_or(0);
        if price > best {
            return Verdict::AlreadyBest { competing: all };
        }
        let Some(new) = outbid(best) else {
            return Verdict::NoCompetition;
        };
        let mut r = Reprice {
            price: new,
            best,
            best_units: units(&|p| p == best),
            ahead: units(&|p| p >= price),
            competing: all,
            relist_fee: fee(new),
            depth,
            break_even: None,
            impact: None,
        };
        let Some(exit) = side(false).map(|(p, _)| p).min() else {
            return Verdict::NoExit(r);
        };
        if depth < n {
            return Verdict::Thin(r);
        }
        r.impact = buy_net(fees, price, new, exit, n);
        r.break_even = break_even(n, false, |p| buy_net(fees, price, p, exit, n));
        match r.impact {
            Some(v) if v > 0 => Verdict::Worth(r),
            _ => Verdict::Loses(r),
        }
    } else {
        let best = competing.iter().map(|(p, _)| *p).min().unwrap_or(0);
        if price < best {
            return Verdict::AlreadyBest { competing: all };
        }
        let Some(new) = undercut(best) else {
            return Verdict::NoCompetition;
        };
        let mut r = Reprice {
            price: new,
            best,
            best_units: units(&|p| p == best),
            ahead: units(&|p| p <= price),
            competing: all,
            relist_fee: fee(new),
            depth,
            break_even: None,
            impact: None,
        };
        if depth < n {
            return Verdict::Thin(r);
        }
        let Some(cost) = basis else {
            return Verdict::NoCostBasis(r);
        };
        r.impact = sell_net(fees, price, new, n).map(|net| net - cost);
        r.break_even = break_even(n, true, |p| {
            sell_net(fees, price, p, n).map(|net| net - cost)
        });
        match r.impact {
            Some(v) if v > 0 => Verdict::Worth(r),
            _ => Verdict::Loses(r),
        }
    }
}

/// A pilot's explicit request from the trading panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Record that `from` moved exactly `units` to `to` for this sale of
    /// `to`'s: the quantity the button showed when it was clicked.
    Cover {
        from: i64,
        to: i64,
        sale: i64,
        units: i64,
    },
    /// Remove a recorded move.
    Undo(i64),
}

#[derive(Debug, Default)]
pub struct TradeState {
    pub ledger: Ledger,
    pub loaded: bool,
    pub excluded: BTreeSet<i64>,
    pub action: Option<Action>,
    pub notice: Option<&'static str>,
    report: Option<Arc<Report>>,
    pub(crate) next_move: i64,
}

/// Shown when a cover request no longer matches the figures it was made
/// from, and nothing was recorded.
pub const COVER_CHANGED: &str = "No change · that sale's figures changed, check them again";

impl TradeState {
    /// The reconciliation of the loaded ledger, computed once per change.
    pub fn report(&mut self) -> Arc<Report> {
        let ledger = &self.ledger;
        self.report
            .get_or_insert_with(|| Arc::new(reconcile(ledger)))
            .clone()
    }

    pub fn adopt(&mut self, ledger: Ledger) {
        self.ledger = ledger;
        self.report = None;
        self.loaded = true;
    }

    /// Read storage again on the next frame.
    pub fn invalidate(&mut self) {
        self.loaded = false;
    }

    pub fn set_included(&mut self, owner: i64, include: bool) {
        let changed = if include {
            self.excluded.remove(&owner)
        } else {
            self.excluded.insert(owner)
        };
        if changed {
            tracing::debug!(include, "[UI] trading pilot selection changed");
        }
    }

    /// A pilot left the roster: nothing of theirs stays in memory.
    pub fn remove(&mut self, owner: i64) {
        self.ledger.forget(owner);
        self.report = None;
        self.excluded.remove(&owner);
        if matches!(self.action, Some(Action::Cover { from, to, .. }) if from == owner || to == owner)
        {
            self.action = None;
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The move a cover request records, checked against the current
    /// report: exactly the units clicked, or nothing.
    pub fn cover(&mut self, from: i64, to: i64, sale: i64, units: i64) -> Option<Transfer> {
        cover_move(&self.report(), from, to, sale, units)
    }

    /// Keep a move in memory only (demo mode). A second move from the same
    /// pilot for the same sale tops up the first; returns whether it did.
    pub(crate) fn add_local(&mut self, mut t: Transfer) -> bool {
        self.report = None;
        if let Some(existing) = self
            .ledger
            .transfers
            .iter_mut()
            .find(|x| x.from == t.from && x.to == t.to && x.sale == t.sale)
        {
            existing.units = existing.units.saturating_add(t.units);
            return true;
        }
        self.next_move += 1;
        t.id = self.next_move;
        self.ledger.transfers.push(t);
        false
    }

    pub(crate) fn remove_local(&mut self, id: i64) {
        self.ledger.transfers.retain(|t| t.id != id);
        self.report = None;
    }
}

impl AppState {
    /// Pilots whose trades the panel shows and totals.
    pub fn trade_pilots(&self) -> BTreeSet<i64> {
        self.characters
            .iter()
            .map(|c| c.character_id)
            .filter(|id| !self.trade.excluded.contains(id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LYRA: i64 = 900_000_001;
    const ORION: i64 = 900_000_002;
    const VEGA: i64 = 900_000_003;
    const TRIT: i64 = 34;
    const JITA: i64 = 60_003_760;
    const NOW: i64 = 1_796_000_000;

    fn fill(owner: i64, id: i64, at: i64, units: i64, isk: i64, buy: bool) -> Fill {
        Fill {
            owner,
            id,
            at,
            type_id: TRIT,
            location: JITA,
            units,
            unit_cents: isk * 100,
            buy,
            personal: true,
        }
    }

    fn buy(owner: i64, id: i64, at: i64, units: i64, isk: i64) -> Fill {
        fill(owner, id, at, units, isk, true)
    }

    fn sell(owner: i64, id: i64, at: i64, units: i64, isk: i64) -> Fill {
        fill(owner, id, at, units, isk, false)
    }

    fn fee(owner: i64, id: i64, kind: FeeKind, isk: i64, trade: Option<i64>) -> Fee {
        Fee {
            owner,
            id,
            at: 50,
            kind,
            cents: isk * 100,
            trade,
        }
    }

    fn ledger(fills: Vec<Fill>, fees: Vec<Fee>) -> Ledger {
        Ledger {
            fills,
            fees,
            ..Ledger::default()
        }
    }

    fn moved(id: i64, from: i64, to: i64, units: i64, sale: i64, at: i64) -> Transfer {
        Transfer {
            id,
            from,
            to,
            type_id: TRIT,
            units,
            sale,
            at,
        }
    }

    fn both() -> BTreeSet<i64> {
        BTreeSet::from([LYRA, ORION, VEGA])
    }

    /// Every cent of every sale is either matched or unmatched, and every
    /// fee line lands in exactly one place: a lot, a sale's matched or
    /// unmatched part, or one of the three unassigned buckets.
    fn conserved(ledger: &Ledger, report: &Report) {
        for s in &report.sales {
            assert_eq!(s.proceeds + s.unmatched_cash, s.unit_cents * s.units);
            assert!(s.matched >= 0 && s.matched <= s.units);
        }
        let buckets = [&report.unnamed, &report.missing, &report.excluded];
        let fees: i64 = report
            .sales
            .iter()
            .map(|s| s.fees.total() + s.unmatched_fees.total())
            .sum::<i64>()
            + buckets
                .iter()
                .flat_map(|b| b.iter())
                .map(|f| f.cents)
                .sum::<i64>();
        let lot_fees: i64 = ledger
            .fees
            .iter()
            .filter(|f| {
                f.trade.is_some_and(|t| {
                    ledger
                        .fills
                        .iter()
                        .any(|x| x.owner == f.owner && x.id == t && x.buy && x.personal)
                })
            })
            .map(|f| f.cents)
            .sum();
        let unique: BTreeMap<(i64, i64), i64> = ledger
            .fees
            .iter()
            .map(|f| ((f.owner, f.id), f.cents))
            .collect();
        assert_eq!(fees + lot_fees, unique.values().sum::<i64>());
    }

    #[test]
    fn realized_trade_return_worked_example_fifo_and_half_even_policy() {
        let ledger = ledger(
            vec![buy(LYRA, 1, 10, 2, 100), sell(LYRA, 2, 20, 1, 130)],
            vec![fee(LYRA, 9, FeeKind::SalesTax, 5, Some(2))],
        );
        let report = reconcile(&ledger);
        let t = report.totals(&both());
        assert_eq!(t.realized(), 2_500, "+25.00 ISK net profit");
        assert_eq!((t.received, t.recovered, t.fees.tax), (13_000, 10_000, 500));
        assert_eq!(report.open.len(), 1);
        assert_eq!((report.open[0].units, report.open[0].cost), (1, 10_000));
        assert_eq!((t.unmatched_sales, t.unnamed.lines), (0, 0));
        conserved(&ledger, &report);
        // Replaying identical ESI pages changes nothing.
        let mut replayed = ledger.clone();
        replayed.fills.extend(ledger.fills.clone());
        replayed.fees.extend(ledger.fees.clone());
        assert_eq!(reconcile(&replayed), report);
        assert!(LOT_POLICY.starts_with("FIFO"));
        assert_eq!(ROUNDING_POLICY, "Amounts round to 0.01 ISK, ties to even");
    }

    #[test]
    fn realized_trade_return_partial_fills_span_lots_oldest_first() {
        // 3 at 100, then 3 at 110; sales of 2, then 3 (spanning both lots),
        // then 1. A 10 ISK tax on the 3-unit sale splits evenly.
        let ledger = ledger(
            vec![
                buy(LYRA, 1, 10, 3, 100),
                buy(LYRA, 2, 20, 3, 110),
                sell(LYRA, 3, 30, 2, 130),
                sell(LYRA, 4, 40, 3, 130),
                sell(LYRA, 5, 50, 1, 130),
            ],
            vec![fee(LYRA, 9, FeeKind::SalesTax, 10, Some(4))],
        );
        let report = reconcile(&ledger);
        let costs: Vec<i64> = report.sales.iter().map(|s| s.cost).collect();
        assert_eq!(costs, vec![20_000, 10_000 + 22_000, 11_000]);
        assert_eq!(report.sales[1].fees.tax, 1_000);
        assert!(report.open.is_empty());
        let t = report.totals(&both());
        assert_eq!(t.realized(), 6 * 13_000 - 63_000 - 1_000);
        conserved(&ledger, &report);
    }

    #[test]
    fn realized_trade_return_split_lot_cost_and_fees_round_half_even_and_conserve() {
        // 3 units at 0.33 ISK plus a named 0.01 ISK purchase fee cost 1.00
        // ISK and sell off one at a time as 0.33, 0.34 (0.335 rounds half
        // to even) and 0.33. A 0.01 ISK tax over 2 units with 1 matched
        // gives the matched half 0.005, which rounds to even (0.00).
        let mut a = buy(LYRA, 1, 10, 3, 0);
        a.unit_cents = 33;
        let mut b = buy(LYRA, 2, 45, 1, 0);
        b.unit_cents = 1;
        let cent = |id, kind, trade| Fee {
            cents: 1,
            ..fee(LYRA, id, kind, 0, Some(trade))
        };
        let ledger = ledger(
            vec![
                a,
                sell(LYRA, 3, 20, 1, 1),
                sell(LYRA, 4, 30, 1, 1),
                sell(LYRA, 5, 40, 1, 1),
                b,
                sell(LYRA, 6, 50, 2, 1),
            ],
            vec![cent(8, FeeKind::Broker, 1), cent(9, FeeKind::SalesTax, 6)],
        );
        let report = reconcile(&ledger);
        let costs: Vec<i64> = report.sales.iter().map(|s| s.cost).collect();
        assert_eq!(costs, vec![33, 34, 33, 1]);
        let last = &report.sales[3];
        assert_eq!((last.matched, last.unmatched()), (1, 1));
        assert_eq!((last.fees.tax, last.unmatched_fees.tax), (0, 1));
        assert_eq!(cents_share(1, 1, 2), 0);
        assert_eq!(cents_share(3, 1, 2), 2);
        assert_eq!(cents_share(100, 1, 3), 33);
        assert_eq!(cents_share(-5, 1, 2), -2);
        assert_eq!(isk_cents(0.125), Some(12));
        assert_eq!(isk_cents(0.375), Some(38));
        assert_eq!(sales_tax_cents(119_900, 0), 8_992);
        assert_eq!(sales_tax_cents(100_000, 5), 3_375);
        conserved(&ledger, &report);
    }

    #[test]
    fn realized_trade_return_missing_purchase_history_is_unmatched_never_zero_cost() {
        let ledger = ledger(
            vec![buy(LYRA, 1, 10, 1, 100), sell(LYRA, 2, 20, 4, 130)],
            vec![fee(LYRA, 9, FeeKind::SalesTax, 8, Some(2))],
        );
        let report = reconcile(&ledger);
        let s = &report.sales[0];
        assert_eq!((s.matched, s.unmatched()), (1, 3));
        assert_eq!((s.unmatched_cash, s.unmatched_fees.tax), (39_000, 600));
        let t = report.totals(&both());
        assert_eq!(t.realized(), 13_000 - 10_000 - 200);
        assert_eq!(
            (t.unmatched_sales, t.unmatched_units, t.unmatched_cash),
            (1, 3, 39_000)
        );
        // The 6.00 ISK of tax on the unmatched units has its own total.
        assert_eq!(t.unmatched_fees.tax, 600);
        assert_eq!(t.fees.tax + t.unmatched_fees.tax, 800);
        assert!(
            t.realized() < t.received,
            "unmatched cash never becomes profit"
        );
        conserved(&ledger, &report);
    }

    #[test]
    fn realized_trade_return_fee_lines_land_in_exactly_one_named_bucket() {
        // A listing fee naming nothing, a tax naming a sale this device has
        // not stored, and a tax naming a corporation trade each keep their
        // own bucket; none is charged to Lyra's personal sale.
        let mut corp = sell(LYRA, 3, 30, 1, 200);
        corp.personal = false;
        let ledger = ledger(
            vec![buy(LYRA, 1, 10, 2, 100), sell(LYRA, 2, 20, 1, 130), corp],
            vec![
                fee(LYRA, 7, FeeKind::Broker, 39, None),
                fee(LYRA, 8, FeeKind::SalesTax, 4, Some(99)),
                fee(LYRA, 9, FeeKind::SalesTax, 15, Some(3)),
            ],
        );
        let report = reconcile(&ledger);
        let t = report.totals(&both());
        assert_eq!(t.realized(), 3_000);
        assert_eq!((t.unnamed.fees.broker, t.unnamed.lines), (3_900, 1));
        assert_eq!((t.missing.fees.tax, t.missing.lines), (400, 1));
        assert_eq!((t.excluded.fees.tax, t.excluded.lines), (1_500, 1));
        assert_eq!(t.fees, FeeSplit::default());
        assert_eq!(report.corporation, 1);
        conserved(&ledger, &report);
        // An excluded pilot's buckets leave the totals.
        assert_eq!(
            report.totals(&BTreeSet::from([ORION])).unnamed,
            Bucket::default()
        );
    }

    #[test]
    fn realized_trade_return_pilots_never_pool_lots_without_a_recorded_move() {
        let mut ledger = ledger(
            vec![buy(LYRA, 1, 10, 2, 100), sell(ORION, 2, 20, 2, 130)],
            vec![],
        );
        let report = reconcile(&ledger);
        let t = report.totals(&both());
        assert_eq!(t.realized(), 0, "Lyra's purchase cannot back Orion's sale");
        assert_eq!(t.unmatched_units, 2);
        assert_eq!(report.lots(LYRA, TRIT).map(|l| l.units).sum::<i64>(), 2);
        assert_eq!(report.sales[0].cover, vec![(LYRA, 2)]);

        // An explicit move reconciles it at Lyra's cost, just before the sale.
        let mut state = TradeState::default();
        state.adopt(ledger.clone());
        let t1 = state.cover(LYRA, ORION, 2, 2).unwrap();
        assert_eq!((t1.units, t1.at, t1.type_id), (2, 20, TRIT));
        assert!(state.cover(ORION, ORION, 2, 2).is_none());
        ledger.transfers.push(Transfer { id: 1, ..t1 });
        let report = reconcile(&ledger);
        let t = report.totals(&both());
        assert_eq!(t.realized(), 2 * (13_000 - 10_000));
        assert_eq!(t.unmatched_units, 0);
        assert!(report.open.is_empty());
        assert_eq!(report.moves[0].covered, 2);
        // Lyra alone selected shows none of Orion's profit.
        assert_eq!(report.totals(&BTreeSet::from([LYRA])).realized(), 0);
    }

    #[test]
    fn realized_trade_return_a_move_never_covers_more_than_the_source_held() {
        let mut ledger = ledger(
            vec![buy(LYRA, 1, 10, 1, 100), sell(ORION, 2, 20, 3, 130)],
            vec![],
        );
        ledger.transfers = vec![moved(4, LYRA, ORION, 3, 2, 20)];
        let report = reconcile(&ledger);
        assert_eq!(report.moves[0].covered, 1);
        assert_eq!(report.sales[0].matched, 1);
        assert_eq!(report.sales[0].unmatched(), 2);
    }

    #[test]
    fn realized_trade_return_moves_are_rechecked_against_the_sale_after_undo_or_removal() {
        // Orion (B) buys before Lyra (A); Vega (C) sells before Orion.
        // Cover Vega's sale from Orion, then Orion's from Lyra.
        let mut ledger = ledger(
            vec![
                buy(ORION, 1, 10, 1, 100),
                buy(LYRA, 2, 15, 1, 90),
                sell(VEGA, 3, 20, 1, 130),
                sell(ORION, 4, 30, 1, 130),
            ],
            vec![],
        );
        let mut state = TradeState::default();
        state.adopt(ledger.clone());
        let first = state.cover(ORION, VEGA, 3, 1).unwrap();
        state.add_local(first);
        let second = state.cover(LYRA, ORION, 4, 1).unwrap();
        state.add_local(second);
        let chained = state.report();
        assert_eq!(chained.totals(&both()).unmatched_units, 0);
        assert!(chained.open.is_empty());
        ledger.transfers = state.ledger.transfers.clone();

        let settled = |report: &Report| {
            // Orion sells his own lot; Lyra keeps hers; the second move
            // covers nothing because Orion's sale no longer lacks a unit.
            let orion = report.sales.iter().find(|s| s.owner == ORION).unwrap();
            assert_eq!((orion.matched, orion.cost), (1, 10_000));
            assert_eq!(report.open.len(), 1);
            assert_eq!((report.open[0].owner, report.open[0].cost), (LYRA, 9_000));
            let second = report
                .moves
                .iter()
                .find(|m| m.transfer.from == LYRA)
                .unwrap();
            assert_eq!(second.covered, 0);
        };
        // Undoing the first move, in memory and on reload.
        let mut undone = TradeState::default();
        undone.adopt(ledger.clone());
        let first_id = undone.ledger.transfers[0].id;
        undone.remove_local(first_id);
        settled(&undone.report());
        let mut reloaded = ledger.clone();
        reloaded.transfers.retain(|t| t.id != first_id);
        settled(&reconcile(&reloaded));
        // Removing Vega, the first move's receiver.
        let mut removed = TradeState::default();
        removed.adopt(ledger);
        removed.remove(VEGA);
        settled(&removed.report());
    }

    #[test]
    fn realized_trade_return_cover_records_exactly_the_clicked_units_or_nothing() {
        let ledger = ledger(
            vec![buy(LYRA, 1, 10, 3, 100), sell(ORION, 2, 20, 2, 130)],
            vec![],
        );
        let mut state = TradeState::default();
        state.adopt(ledger);
        // More than the sale lacks, or none at all, records nothing.
        assert!(state.cover(LYRA, ORION, 2, 3).is_none());
        assert!(state.cover(LYRA, ORION, 2, 0).is_none());
        // One unit now, then a top-up of one more: one move of 2 units.
        let one = state.cover(LYRA, ORION, 2, 1).unwrap();
        assert_eq!(one.units, 1);
        assert!(!state.add_local(one));
        assert_eq!(state.report().sales[0].unmatched(), 1);
        assert!(state.cover(LYRA, ORION, 2, 2).is_none(), "only 1 left");
        let more = state.cover(LYRA, ORION, 2, 1).unwrap();
        assert!(state.add_local(more), "tops up the existing move");
        assert_eq!(state.ledger.transfers.len(), 1);
        assert_eq!(state.ledger.transfers[0].units, 2);
        let report = state.report();
        assert_eq!(report.sales[0].unmatched(), 0);
        assert_eq!(report.moves[0].covered, 2);
        assert!(state.cover(LYRA, ORION, 2, 1).is_none(), "nothing left");
    }

    #[test]
    fn realized_trade_return_history_gap_sets_older_lots_aside() {
        let mut ledger = ledger(
            vec![buy(LYRA, 1, 10, 2, 100), sell(LYRA, 3, 30, 1, 130)],
            vec![],
        );
        let matched = reconcile(&ledger);
        assert_eq!(
            matched.sales[0].matched, 1,
            "without a gap the lot backs it"
        );
        // A gap between the purchase and the sale: rows in between, such as
        // another sale of these units, may be missing.
        ledger.gaps = vec![Gap {
            owner: LYRA,
            after_at: 10,
            after_id: 1,
            before_at: 30,
            before_id: 3,
        }];
        let report = reconcile(&ledger);
        let s = &report.sales[0];
        assert_eq!((s.matched, s.unmatched(), s.after_gap), (0, 1, true));
        assert!(report.open.is_empty());
        assert_eq!(report.set_aside.len(), 1);
        assert_eq!(report.gaps.len(), 1);
        assert_eq!(report.gaps[0].1, 2, "the gap set aside both units");
        let t = report.totals(&both());
        assert_eq!((t.realized(), t.gap_sales, t.set_aside_units), (0, 1, 2));
        assert!(s.cover.is_empty(), "set-aside lots cannot be moved either");
        // A purchase after the gap backs later sales as usual, and a
        // duplicate gap row changes nothing.
        ledger.fills.push(buy(LYRA, 4, 40, 1, 110));
        ledger.fills.push(sell(LYRA, 5, 50, 1, 130));
        ledger.gaps.push(ledger.gaps[0]);
        let report = reconcile(&ledger);
        assert_eq!(report.sales[1].cost, 11_000);
        assert!(!report.sales[1].after_gap);
        // Orion's history has no gap, so his lots are untouched by Lyra's.
        ledger.fills.push(buy(ORION, 6, 5, 1, 100));
        ledger.fills.push(sell(ORION, 7, 60, 1, 130));
        let report = reconcile(&ledger);
        let orion = report.sales.iter().find(|s| s.owner == ORION).unwrap();
        assert_eq!(orion.matched, 1);
        conserved(&ledger, &report);
    }

    #[test]
    fn realized_trade_return_cancelled_order_fee_and_unrelated_transfers_stay_out() {
        // A sell order fills 3 of 10, then is cancelled. Its broker fee
        // names no transaction; a donation and a corporation trade are
        // not this pilot's trades at all.
        let mut corp = sell(LYRA, 3, 30, 5, 200);
        corp.personal = false;
        let ledger = ledger(
            vec![buy(LYRA, 1, 10, 10, 100), sell(LYRA, 2, 20, 3, 130), corp],
            vec![
                fee(LYRA, 8, FeeKind::Broker, 39, None),
                fee(LYRA, 9, FeeKind::SalesTax, 4, Some(3)),
            ],
        );
        let report = reconcile(&ledger);
        let t = report.totals(&both());
        assert_eq!(t.realized(), 3 * 3_000);
        assert_eq!(t.open_units, 7, "cancelled units stay open at cost");
        assert_eq!(t.open_cost, 70_000);
        assert_eq!((t.unnamed.fees.broker, t.excluded.fees.tax), (3_900, 400));
        assert_eq!((t.unnamed.lines, t.excluded.lines), (1, 1));
        assert_eq!(report.corporation, 1);
        conserved(&ledger, &report);
        // Journal lines that are not fees never become ledger rows.
        let journal = [
            crate::esi::models::WalletJournalItem {
                id: 1,
                amount: -1_000.0,
                ref_type: "player_donation".into(),
                date: "2026-12-01T00:00:00Z".into(),
                ..Default::default()
            },
            crate::esi::models::WalletJournalItem {
                id: 2,
                amount: 500.0,
                ref_type: "market_transaction".into(),
                date: "2026-12-01T00:00:00Z".into(),
                ..Default::default()
            },
        ];
        assert!(crate::storage::trade_reconciliation::fees_from(LYRA, &journal).is_empty());
    }

    #[test]
    fn realized_trade_return_named_purchase_fees_raise_the_lot_cost() {
        let ledger = ledger(
            vec![buy(LYRA, 1, 10, 2, 100), sell(LYRA, 2, 20, 1, 130)],
            vec![fee(LYRA, 9, FeeKind::Broker, 3, Some(1))],
        );
        let report = reconcile(&ledger);
        assert_eq!(report.sales[0].cost, 10_150);
        assert_eq!(report.open[0].cost, 10_150);
        conserved(&ledger, &report);
    }

    fn order(id: i64, buy: bool, price: f64, remaining: i64) -> CharacterOrder {
        CharacterOrder {
            order_id: id,
            type_id: TRIT,
            location_id: JITA,
            price,
            volume_remain: remaining,
            volume_total: remaining,
            is_buy_order: buy,
            issued: "2026-11-30T00:00:00Z".into(),
            duration: 90,
            ..Default::default()
        }
    }

    fn rival(id: i64, buy: bool, price: f64, units: i64, location: i64) -> RegionalOrder {
        RegionalOrder {
            order_id: id,
            type_id: TRIT,
            location_id: location,
            price,
            volume_remain: units,
            volume_total: units,
            is_buy_order: buy,
            issued: "2026-11-30T00:00:00Z".into(),
            duration: 90,
            ..Default::default()
        }
    }

    fn held(units: i64, isk: i64) -> Report {
        reconcile(&ledger(vec![buy(LYRA, 1, 10, units, isk)], vec![]))
    }

    fn one(
        orders: &[CharacterOrder],
        book: &[RegionalOrder],
        current: bool,
        report: &Report,
    ) -> Vec<Candidate> {
        let view = BookView {
            type_id: TRIT,
            orders: book,
            current,
        };
        repricing(LYRA, orders, Some(view), report, SaleFees::default(), NOW)
    }

    /// Bids deep enough that a sell order of up to 500 units could trade.
    fn deep_bids() -> RegionalOrder {
        rival(90, true, 50.0, 500, JITA)
    }

    #[test]
    fn realized_trade_return_modify_fee_uses_exact_integer_eve_rule() {
        let fees = SaleFees::default();
        // 150 units at 66.70 ISK: 1.5% of 10,005.00 ISK is 150.075, which
        // rounds half to even to 150.08. The float path gave 150.07.
        assert_eq!(fees.modify_fee_cents(1_000_500, 1_000_500), Some(15_008));
        assert_eq!(isk_cents(10_005.0 * (3.0 / 100.0) * 0.5), Some(15_007));
        // A price cut pays only the discounted part; a raise pays the full
        // 3% on the increase as well; the whole fee is at least 100 ISK.
        assert_eq!(fees.modify_fee_cents(2_000_000, 1_000_000), Some(15_000));
        assert_eq!(fees.modify_fee_cents(500_000, 1_000_000), Some(30_000));
        assert_eq!(fees.modify_fee_cents(1_000, 2_000), Some(10_000));
        let skilled = SaleFees {
            advanced_broker_relations: 5,
            ..fees
        };
        assert_eq!(skilled.modify_fee_cents(2_000_000, 1_000_000), Some(10_000));
        assert_eq!(
            skilled.modify_fee_cents(10_000_000, 10_000_000),
            Some(60_000)
        );
        assert_eq!(fees.listing_fee_cents(1_150_000), Some(34_500));
        assert_eq!(fees.listing_fee_cents(100), Some(10_000));
        assert_eq!(fees.modify_fee_cents(0, 1), None);
    }

    #[test]
    fn realized_trade_return_raising_a_bid_pays_broker_fee_on_the_increase() {
        // 100 units bid at 50 ISK; outbidding a 99.99 bid moves to 100.00,
        // resold at a 115 ISK ask. Resale nets 11,500 - 862.50 tax - 345.00
        // broker = 10,292.50; the bids cost 10,000 and the modification
        // 150 (discounted) + 150 (3% of the 5,000 increase) = 300 ISK.
        // Net -7.50 ISK: suppressed, never ranked.
        let mine = [order(70, true, 50.0, 100)];
        let book = [
            rival(80, true, 99.99, 40, JITA),
            rival(81, false, 115.0, 500, JITA),
        ];
        let out = one(&mine, &book, true, &Report::default());
        let Verdict::Loses(r) = out[0].verdict else {
            panic!("expected a suppressed bid, got {:?}", out[0].verdict);
        };
        assert_eq!((r.price, r.relist_fee, r.depth), (10_000, 30_000, 100));
        assert_eq!(r.impact, Some(-750));
        assert!(r.break_even.unwrap() < r.price);
        assert_eq!(r.break_even.and_then(tick_down), r.break_even, "valid tick");
    }

    #[test]
    fn realized_trade_return_relist_fee_flips_a_repricing_move_negative() {
        // 10 units bought at 105 ISK, listed at 130 while a rival asks 120.
        // Undercutting to 119.90 nets 1199.00 - 89.92 tax (89.925 rounds
        // half to even) - 1050.00 cost = +59.08 ISK before the relist fee,
        // but the 100 ISK minimum relist fee leaves -40.92 ISK. The move is
        // suppressed, never ranked.
        let report = held(10, 105);
        let mine = [order(70, false, 130.0, 10)];
        let book = [
            rival(80, false, 120.0, 50, JITA),
            rival(81, false, 125.0, 5, JITA),
            deep_bids(),
        ];
        let out = one(&mine, &book, true, &report);
        let Verdict::Loses(r) = out[0].verdict else {
            panic!("expected a suppressed move, got {:?}", out[0].verdict);
        };
        assert_eq!((r.price, r.best, r.best_units), (11_990, 12_000, 50));
        assert_eq!((r.ahead, r.competing), (55, 55));
        assert_eq!(r.relist_fee, 10_000);
        assert_eq!(r.impact, Some(-4_092));
        assert_eq!(
            119_900 - 8_992 - 105_000,
            5_908,
            "positive before relisting"
        );
        // Break-even is the lowest price EVE accepts that still breaks
        // even: 124.33 ISK exactly, placed at 124.40 (four figures).
        let even = r.break_even.unwrap();
        assert_eq!(even, 12_440);
        let at = |p| sell_net(SaleFees::default(), 13_000, p, 10).unwrap() - 105_000;
        assert!(at(even) >= 0 && at(undercut(even).unwrap()) < 0);
        assert!(!out[0].ranked());
    }

    #[test]
    fn realized_trade_return_worth_moves_rank_by_impact_then_idle_then_expiry() {
        let report = held(300, 50);
        let mut a = order(70, false, 130.0, 100);
        let mut b = order(71, false, 140.0, 100);
        b.issued = "2026-11-20T00:00:00Z".into();
        let c = order(72, false, 150.0, 100);
        a.issued = "2026-11-25T00:00:00Z".into();
        let book = [rival(80, false, 120.0, 10, JITA), deep_bids()];
        let out = one(&[c, a, b], &book, true, &report);
        assert!(out.iter().all(Candidate::ranked));
        // Every order undercuts to the same price, so impact ties and the
        // longest idle leads.
        let ids: Vec<i64> = out.iter().map(|c| c.order_id).collect();
        assert_eq!(ids, vec![71, 70, 72]);
        assert!(out[0].idle.unwrap() > out[1].idle.unwrap());
        assert!(out[0].expires_in.unwrap() < out[1].expires_in.unwrap());
    }

    #[test]
    fn realized_trade_return_thin_min_volume_and_expired_rivals_are_never_ranked() {
        let report = held(10, 50);
        let mine = [order(70, false, 130.0, 10)];
        let ask = rival(80, false, 120.0, 50, JITA);
        // Bids for 9 of the 10 units: too thin to price the move.
        let thin = [ask.clone(), rival(90, true, 50.0, 9, JITA)];
        let out = one(&mine, &thin, true, &report);
        assert!(matches!(out[0].verdict, Verdict::Thin(r) if r.depth == 9));
        assert!(!out[0].ranked());
        // A bid for 50 that only buys 20 or more at once cannot take 10.
        let mut picky = rival(90, true, 50.0, 50, JITA);
        picky.min_volume = 20;
        let out = one(&mine, &[ask.clone(), picky.clone()], true, &report);
        assert!(matches!(out[0].verdict, Verdict::Thin(r) if r.depth == 0));
        picky.min_volume = 5;
        let out = one(&mine, &[ask.clone(), picky], true, &report);
        assert!(out[0].ranked(), "a minimum it can meet counts in full");
        // Expired rivals neither set the best price nor add depth.
        let mut stale_ask = rival(81, false, 110.0, 50, JITA);
        stale_ask.issued = "2026-01-01T00:00:00Z".into();
        let mut stale_bid = rival(91, true, 60.0, 500, JITA);
        stale_bid.issued = "2026-01-01T00:00:00Z".into();
        let book = [ask.clone(), stale_ask.clone(), stale_bid, deep_bids()];
        let out = one(&mine, &book, true, &report);
        let Verdict::Worth(r) = out[0].verdict else {
            panic!("expected a ranked move, got {:?}", out[0].verdict);
        };
        assert_eq!(r.best, 12_000, "the expired 110 ISK ask is ignored");
        let mut unread = rival(82, false, 100.0, 50, JITA);
        unread.issued = String::new();
        let out = one(&mine, &[stale_ask, unread, deep_bids()], true, &report);
        assert_eq!(out[0].verdict, Verdict::NoCompetition);
    }

    #[test]
    fn realized_trade_return_zero_competing_depth_and_stale_books_are_never_ranked() {
        let report = held(10, 100);
        let mine = [order(70, false, 130.0, 10), order(71, true, 90.0, 10)];
        // Competition exists only at another station, and our own order.
        let elsewhere = [
            rival(80, false, 120.0, 50, 60_008_494),
            rival(81, true, 95.0, 50, 60_008_494),
            rival(70, false, 130.0, 10, JITA),
        ];
        let out = one(&mine, &elsewhere, true, &report);
        assert!(out.iter().all(|c| c.verdict == Verdict::NoCompetition));
        let here = [rival(80, false, 120.0, 50, JITA)];
        for c in one(&mine, &here, false, &report) {
            assert_eq!(c.verdict, Verdict::StaleBook);
        }
        let none = repricing(LYRA, &mine, None, &report, SaleFees::default(), NOW);
        assert!(none
            .iter()
            .all(|c| c.verdict == Verdict::NoBook && !c.ranked()));
    }

    #[test]
    fn realized_trade_return_sell_without_purchase_history_is_not_ranked() {
        let report = held(4, 100);
        let mine = [order(70, false, 130.0, 10)];
        let book = [rival(80, false, 120.0, 50, JITA), deep_bids()];
        let out = one(&mine, &book, true, &report);
        assert!(matches!(out[0].verdict, Verdict::NoCostBasis(r) if r.impact.is_none()));
        // Two orders of one item never claim the same lots.
        let report = held(10, 100);
        let mine = [order(70, false, 130.0, 10), order(71, false, 131.0, 10)];
        let out = one(&mine, &book, true, &report);
        let worth = out.iter().filter(|c| c.ranked()).count();
        let missing = out
            .iter()
            .filter(|c| matches!(c.verdict, Verdict::NoCostBasis(_)))
            .count();
        assert_eq!((worth, missing), (1, 1));
    }

    #[test]
    fn realized_trade_return_corporate_and_expired_sells_never_take_personal_lots() {
        // The oldest lot cost 200 ISK a unit, the next 50. A cheaper
        // corporation order or an expired personal order used to take the
        // expensive lot first and leave the live order the cheap one, which
        // ranked a losing move. Neither holds the pilot's units now.
        let report = reconcile(&ledger(
            vec![buy(LYRA, 1, 10, 10, 200), buy(LYRA, 2, 20, 10, 50)],
            vec![],
        ));
        let mut corp = order(68, false, 100.0, 10);
        corp.is_corporation = true;
        let mut expired = order(69, false, 101.0, 10);
        expired.issued = "2026-01-01T00:00:00Z".into();
        let live = order(70, false, 130.0, 10);
        let book = [rival(80, false, 120.0, 50, JITA), deep_bids()];
        for blocker in [corp, expired] {
            let out = one(&[blocker, live.clone()], &book, true, &report);
            let mine = out.iter().find(|c| c.order_id == 70).unwrap();
            let Verdict::Loses(r) = mine.verdict else {
                panic!(
                    "expected the 200 ISK lot to sink it, got {:?}",
                    mine.verdict
                );
            };
            // 1,199.00 - 89.92 tax - 100.00 fee - 2,000.00 FIFO cost.
            assert_eq!(r.impact, Some(119_900 - 8_992 - 10_000 - 200_000));
            assert_eq!(out.iter().filter(|c| c.ranked()).count(), 0);
        }
    }

    #[test]
    fn realized_trade_return_buy_orders_need_a_resale_ask_and_respect_expiry() {
        let report = Report::default();
        let mut mine = [order(70, true, 90.0, 100)];
        let bids = [rival(80, true, 95.0, 50, JITA)];
        let out = one(&mine, &bids, true, &report);
        assert!(matches!(out[0].verdict, Verdict::NoExit(r) if r.price == 9_501));
        // A 10-unit ask cannot take 100 units: thin, never ranked.
        let thin = [
            rival(80, true, 95.0, 50, JITA),
            rival(81, false, 130.0, 10, JITA),
        ];
        assert!(matches!(
            one(&mine, &thin, true, &report)[0].verdict,
            Verdict::Thin(r) if r.depth == 10
        ));
        let book = [
            rival(80, true, 95.0, 50, JITA),
            rival(81, false, 130.0, 500, JITA),
        ];
        let out = one(&mine, &book, true, &report);
        let Verdict::Worth(r) = out[0].verdict else {
            panic!("expected a ranked bid, got {:?}", out[0].verdict);
        };
        assert!(r.impact.unwrap() > 0 && r.break_even.unwrap() >= r.price);
        let low = [
            rival(80, true, 95.0, 50, JITA),
            rival(81, false, 99.0, 500, JITA),
        ];
        assert!(matches!(
            one(&mine, &low, true, &report)[0].verdict,
            Verdict::Loses(_)
        ));
        mine[0].issued = "2026-01-01T00:00:00Z".into();
        assert_eq!(
            one(&mine, &book, true, &report)[0].verdict,
            Verdict::Expired
        );
        mine[0].issued = "2026-11-30T00:00:00Z".into();
        mine[0].price = 96.0;
        assert_eq!(
            one(&mine, &book, true, &report)[0].verdict,
            Verdict::AlreadyBest { competing: 50 }
        );
        mine[0].is_corporation = true;
        assert_eq!(
            one(&mine, &book, true, &report)[0].verdict,
            Verdict::Corporation
        );
    }

    #[test]
    fn realized_trade_return_generated_ledgers_conserve_cash_and_never_pool() {
        // Deterministic pseudo-random ledgers: any sequence of buys, sells,
        // duplicate replays, fees, moves and gaps conserves every cent, and
        // a pilot's matched, open and set-aside units never exceed what that
        // pilot bought plus what moves really brought in.
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % m) as i64
        };
        for _ in 0..200 {
            let mut ledger = Ledger::default();
            for id in 1..=12 {
                let owner = if next(2) == 0 { LYRA } else { ORION };
                let units = 1 + next(9);
                let mut f = fill(owner, id, next(50), units, 1 + next(300), next(2) == 0);
                f.unit_cents += next(100);
                ledger.fills.push(f);
                if next(3) == 0 {
                    ledger.fees.push(Fee {
                        cents: 1 + next(5_000),
                        ..fee(owner, 100 + id, FeeKind::SalesTax, 0, Some(id + next(3)))
                    });
                }
            }
            for id in 1..=next(3) {
                let sale = 1 + next(12);
                let (from, to) = if next(2) == 0 {
                    (LYRA, ORION)
                } else {
                    (ORION, LYRA)
                };
                ledger
                    .transfers
                    .push(moved(id, from, to, 1 + next(9), sale, next(50)));
            }
            if next(4) == 0 {
                let at = next(50);
                ledger.gaps.push(Gap {
                    owner: LYRA,
                    after_at: at,
                    after_id: 0,
                    before_at: at,
                    before_id: next(13),
                });
            }
            let mut replay = ledger.clone();
            replay.fills.extend(ledger.fills.iter().rev().cloned());
            replay.fees.extend(ledger.fees.iter().cloned());
            let report = reconcile(&ledger);
            assert_eq!(reconcile(&replay), report);
            conserved(&ledger, &report);
            for owner in [LYRA, ORION] {
                let bought: i64 = ledger
                    .fills
                    .iter()
                    .filter(|f| f.owner == owner && f.buy)
                    .map(|f| f.units)
                    .sum();
                let net_in: i64 = report
                    .moves
                    .iter()
                    .map(|m| match m.transfer {
                        Transfer { to, .. } if to == owner => m.covered,
                        Transfer { from, .. } if from == owner => -m.covered,
                        _ => 0,
                    })
                    .sum();
                let matched: i64 = report
                    .sales
                    .iter()
                    .filter(|s| s.owner == owner)
                    .map(|s| s.matched)
                    .sum();
                let open: i64 = report.lots(owner, TRIT).map(|l| l.units).sum();
                let aside: i64 = report
                    .set_aside
                    .iter()
                    .filter(|l| l.owner == owner)
                    .map(|l| l.units)
                    .sum();
                assert_eq!(
                    matched + open + aside,
                    bought + net_in,
                    "lots conserve units per pilot"
                );
                for m in &report.moves {
                    assert!(m.covered >= 0 && m.covered <= m.transfer.units);
                }
            }
        }
    }

    #[test]
    fn realized_trade_return_removed_pilot_leaves_no_rows_or_pending_cover() {
        let mut state = TradeState::default();
        let mut stored = ledger(
            vec![buy(LYRA, 1, 10, 2, 100), sell(ORION, 2, 20, 2, 130)],
            vec![fee(LYRA, 9, FeeKind::Broker, 1, None)],
        );
        stored.gaps.push(Gap {
            owner: LYRA,
            after_at: 1,
            after_id: 1,
            before_at: 2,
            before_id: 2,
        });
        state.adopt(stored);
        state.excluded.insert(LYRA);
        state.action = Some(Action::Cover {
            from: LYRA,
            to: ORION,
            sale: 2,
            units: 2,
        });
        state.remove(LYRA);
        assert!(state.action.is_none());
        assert!(state.excluded.is_empty());
        assert!(state.ledger.fills.iter().all(|f| f.owner != LYRA));
        assert!(state.ledger.fees.is_empty());
        assert!(state.ledger.gaps.is_empty());
        assert!(state.report().open.is_empty());
    }
}
