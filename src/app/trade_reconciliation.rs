//! Realized trading profit and fee-aware repricing (#691).
//!
//! Lot policy: FIFO per pilot. A purchase opens a lot for the pilot who
//! bought it, and a sale consumes that pilot's oldest open lot of the same
//! item first. Lots never pool across pilots. A move a pilot records
//! explicitly hands the source pilot's oldest lots to the receiving pilot
//! at their original cost, just before the sale it backs. Units sold with
//! no lot behind them are unmatched: their cash is reported on its own and
//! never earns profit at a zero cost.
//!
//! Fees count against a trade only when the wallet journal names that
//! transaction. A named fee on a purchase raises that lot's cost; on a sale
//! it reduces that sale's profit. Every other broker or tax line stays in
//! its own unassigned bucket. Corporation-wallet trades are left out.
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
pub use crate::storage::trade_reconciliation::{Fee, FeeKind, Fill, Ledger, Transfer};
pub use crate::trade_calculator::ROUNDING_POLICY;
use crate::trade_calculator::{
    cents_share, isk_cents, outbid, sales_tax_cents, undercut, SaleFees, MAX_CENTS,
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
    pub unmatched_fees: FeeSplit,
    /// Units other pilots held of this item when the sale went unmatched:
    /// what an explicit move could cover.
    pub cover: Vec<(i64, i64)>,
}

impl Sale {
    pub fn unmatched(&self) -> i64 {
        self.units - self.matched
    }

    pub fn profit(&self) -> i64 {
        self.proceeds - self.cost - self.fees.total()
    }
}

/// A recorded move and how many of its units the source pilot really held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Move {
    pub transfer: Transfer,
    pub covered: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub sales: Vec<Sale>,
    pub open: Vec<Lot>,
    pub unassigned: Vec<Fee>,
    pub moves: Vec<Move>,
    pub corporation: usize,
    pub since: Option<i64>,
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
    pub unassigned: FeeSplit,
    pub unassigned_lines: usize,
    pub open_units: i64,
    pub open_cost: i64,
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
            if s.unmatched() > 0 {
                t.unmatched_sales += 1;
                t.unmatched_units = t.unmatched_units.saturating_add(s.unmatched());
                t.unmatched_cash = t.unmatched_cash.saturating_add(s.unmatched_cash);
            }
        }
        for f in self.unassigned.iter().filter(|f| pilots.contains(&f.owner)) {
            t.unassigned.add(f.kind, f.cents);
            t.unassigned_lines += 1;
        }
        for lot in self.open.iter().filter(|l| pilots.contains(&l.owner)) {
            t.open_units = t.open_units.saturating_add(lot.units);
            t.open_cost = t.open_cost.saturating_add(lot.cost);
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
    Fill(&'a Fill),
    Move(&'a Transfer),
}

/// Match every pilot's sales against their own purchase lots.
///
/// Replay-safe: a fill, fee line or move that appears twice counts once,
/// keyed by `(pilot, id)`. Events run in time order; a recorded move runs
/// just before the sale it backs.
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
    let mut report = Report::default();
    let mut named: BTreeMap<(i64, i64), FeeSplit> = BTreeMap::new();
    for fee in fees.values() {
        let trade = fee
            .trade
            .and_then(|id| fills.get(&(fee.owner, id)))
            .filter(|f| f.personal);
        match trade {
            Some(f) => named
                .entry((f.owner, f.id))
                .or_default()
                .add(fee.kind, fee.cents),
            None => report.unassigned.push((*fee).clone()),
        }
    }
    let mut events: Vec<((i64, i64, u8, i64), Event<'_>)> = fills
        .values()
        .map(|f| ((f.at, f.id, 1, 0), Event::Fill(f)))
        .chain(
            transfers
                .values()
                .map(|t| ((t.at, t.sale, 0, t.id), Event::Move(t))),
        )
        .collect();
    events.sort_by_key(|(key, _)| *key);
    let mut lots: BTreeMap<(i64, i64), VecDeque<Lot>> = BTreeMap::new();
    for (_, event) in events {
        match event {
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
                let cover = if matched < f.units {
                    lots.iter()
                        .filter(|((owner, kind), _)| *owner != f.owner && *kind == f.type_id)
                        .map(|((owner, _), queue)| (*owner, queue.iter().map(|l| l.units).sum()))
                        .filter(|(_, units): &(i64, i64)| *units > 0)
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
                });
            }
            Event::Move(t) => {
                let taken = take(lots.entry((t.from, t.type_id)).or_default(), t.units);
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
    report.since = fills.values().map(|f| f.at).min();
    report
}

/// What one open order could do now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// One tick past the best competitor still makes money after the
    /// relist fee. Only these are ranked.
    Worth(Reprice),
    /// Suppressed: the move loses money once the relist fee is paid.
    Loses(Reprice),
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
    pub relist_fee: i64,
    /// The worst price at which the move still breaks even.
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

fn checked_gross(price: i64, units: i64) -> Option<i64> {
    price
        .checked_mul(units)
        .filter(|g| *g > 0 && *g <= MAX_CENTS)
}

fn relist_cents(fees: SaleFees, gross: i64) -> Option<i64> {
    isk_cents(fees.relist_fee(gross as f64 / 100.0)?)
}

/// What a sell order nets at `price` per unit after sales tax and the
/// relist fee to move it there.
fn sell_net(fees: SaleFees, price: i64, units: i64) -> Option<i64> {
    let gross = checked_gross(price, units)?;
    let tax = sales_tax_cents(gross, fees.accounting_level);
    Some(gross - tax - relist_cents(fees, gross)?)
}

/// What resale at `exit` nets for a buy order filled at `price`, after
/// the relist fee to move it there and a posted resale's sales tax and
/// broker fee.
fn buy_net(fees: SaleFees, price: i64, exit: i64, units: i64) -> Option<i64> {
    let cost = checked_gross(price, units)?;
    let resale = checked_gross(exit, units)?;
    let commission = fees.broker_percent + fees.scc_percent;
    let listing = isk_cents((resale as f64 / 100.0 * commission / 100.0).max(100.0))?;
    let net = resale - sales_tax_cents(resale, fees.accounting_level) - listing;
    Some(net - cost - relist_cents(fees, cost)?)
}

/// The lowest price (sell) or highest price (buy) at which `net` stays at
/// or above zero. `net` is monotonic in the price.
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
        Some(lo)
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
        Some(lo)
    }
}

/// FIFO cost of each sell order's remaining units. Orders of one item take
/// the pilot's open lots in turn, the cheapest order first, so two orders
/// never claim the same units. `None` when the lots run out.
fn sell_basis(owner: i64, orders: &[&CharacterOrder], report: &Report) -> BTreeMap<i64, i64> {
    let mut sells: Vec<&&CharacterOrder> = orders.iter().filter(|o| !o.is_buy_order).collect();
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
/// best competing order at the same station is worth its relist fee.
///
/// Only [`Verdict::Worth`] candidates are ranked: by net after-fee impact,
/// then the longest idle, then the soonest expiry. A stale or incomplete
/// book, an item with no loaded book, no competition, or a move that loses
/// money after the relist fee is never ranked.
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
    let basis = sell_basis(owner, &live, report);
    let mut out: Vec<Candidate> = live
        .iter()
        .filter_map(|o| {
            let price = isk_cents(o.price).filter(|p| *p > 0)?;
            let issued = rfc3339(&o.issued);
            let expires_in = issued.map(|at| at.saturating_add(o.duration.max(0) * 86_400) - now);
            let verdict = verdict(
                o,
                price,
                expires_in,
                book,
                &own,
                basis.get(&o.order_id),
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
    own: &BTreeSet<i64>,
    basis: Option<&i64>,
    fees: SaleFees,
) -> Verdict {
    if o.is_corporation {
        return Verdict::Corporation;
    }
    if expires_in.is_some_and(|left| left <= 0) {
        return Verdict::Expired;
    }
    let Some(book) = book.filter(|b| b.type_id == o.type_id) else {
        return Verdict::NoBook;
    };
    if !book.current {
        return Verdict::StaleBook;
    }
    let side = |buy: bool| {
        book.orders
            .iter()
            .filter(move |c| {
                c.type_id == o.type_id
                    && c.location_id == o.location_id
                    && c.is_buy_order == buy
                    && !own.contains(&c.order_id)
                    && c.volume_remain > 0
            })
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
    if o.is_buy_order {
        let best = competing.iter().map(|(p, _)| *p).max().unwrap_or(0);
        if price > best {
            return Verdict::AlreadyBest { competing: all };
        }
        let Some(new) = outbid(best) else {
            return Verdict::NoCompetition;
        };
        let exit = side(false).map(|(p, _)| p).min();
        let mut r = Reprice {
            price: new,
            best,
            best_units: units(&|p| p == best),
            ahead: units(&|p| p >= price),
            competing: all,
            relist_fee: checked_gross(new, n)
                .and_then(|g| relist_cents(fees, g))
                .unwrap_or(0),
            break_even: None,
            impact: None,
        };
        let Some(exit) = exit else {
            return Verdict::NoExit(r);
        };
        r.impact = buy_net(fees, new, exit, n);
        r.break_even = break_even(n, false, |p| buy_net(fees, p, exit, n));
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
            relist_fee: checked_gross(new, n)
                .and_then(|g| relist_cents(fees, g))
                .unwrap_or(0),
            break_even: None,
            impact: None,
        };
        let Some(&cost) = basis else {
            return Verdict::NoCostBasis(r);
        };
        r.impact = sell_net(fees, new, n).map(|net| net - cost);
        r.break_even = break_even(n, true, |p| sell_net(fees, p, n).map(|net| net - cost));
        match r.impact {
            Some(v) if v > 0 => Verdict::Worth(r),
            _ => Verdict::Loses(r),
        }
    }
}

/// A pilot's explicit request from the trading panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Record that `from` moved units to `to` for this sale of `to`'s.
    Cover { from: i64, to: i64, sale: i64 },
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

    /// The move a cover request records, sized from the current report:
    /// never more than the sale left unmatched or the source pilot held.
    pub fn cover(&mut self, from: i64, to: i64, sale: i64) -> Option<Transfer> {
        let report = self.report();
        let s = report
            .sales
            .iter()
            .find(|s| s.owner == to && s.id == sale)?;
        let held = s.cover.iter().find(|(p, _)| *p == from)?.1;
        let units = s.unmatched().min(held);
        (units > 0 && from != to).then_some(Transfer {
            id: 0,
            from,
            to,
            type_id: s.type_id,
            units,
            sale,
            at: s.at,
        })
    }

    /// Keep a move in memory only (demo mode).
    pub(crate) fn add_local(&mut self, mut t: Transfer) {
        self.next_move += 1;
        t.id = self.next_move;
        self.ledger.transfers.push(t);
        self.report = None;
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

    fn both() -> BTreeSet<i64> {
        BTreeSet::from([LYRA, ORION])
    }

    /// Every cent of every sale is either matched or unmatched, and every
    /// named fee lands on exactly one side.
    fn conserved(ledger: &Ledger, report: &Report) {
        for s in &report.sales {
            assert_eq!(s.proceeds + s.unmatched_cash, s.unit_cents * s.units);
            assert!(s.matched >= 0 && s.matched <= s.units);
        }
        let fees: i64 = report
            .sales
            .iter()
            .map(|s| s.fees.total() + s.unmatched_fees.total())
            .sum::<i64>()
            + report.unassigned.iter().map(|f| f.cents).sum::<i64>();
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
        let ledger = Ledger {
            fills: vec![buy(LYRA, 1, 10, 2, 100), sell(LYRA, 2, 20, 1, 130)],
            fees: vec![fee(LYRA, 9, FeeKind::SalesTax, 5, Some(2))],
            transfers: vec![],
        };
        let report = reconcile(&ledger);
        let t = report.totals(&both());
        assert_eq!(t.realized(), 2_500, "+25.00 ISK net profit");
        assert_eq!((t.received, t.recovered, t.fees.tax), (13_000, 10_000, 500));
        assert_eq!(report.open.len(), 1);
        assert_eq!((report.open[0].units, report.open[0].cost), (1, 10_000));
        assert_eq!((t.unmatched_sales, t.unassigned_lines), (0, 0));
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
        let ledger = Ledger {
            fills: vec![
                buy(LYRA, 1, 10, 3, 100),
                buy(LYRA, 2, 20, 3, 110),
                sell(LYRA, 3, 30, 2, 130),
                sell(LYRA, 4, 40, 3, 130),
                sell(LYRA, 5, 50, 1, 130),
            ],
            fees: vec![fee(LYRA, 9, FeeKind::SalesTax, 10, Some(4))],
            transfers: vec![],
        };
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
        let ledger = Ledger {
            fills: vec![
                a,
                sell(LYRA, 3, 20, 1, 1),
                sell(LYRA, 4, 30, 1, 1),
                sell(LYRA, 5, 40, 1, 1),
                b,
                sell(LYRA, 6, 50, 2, 1),
            ],
            fees: vec![cent(8, FeeKind::Broker, 1), cent(9, FeeKind::SalesTax, 6)],
            transfers: vec![],
        };
        let report = reconcile(&ledger);
        let costs: Vec<i64> = report.sales.iter().map(|s| s.cost).collect();
        assert_eq!(costs, vec![33, 34, 33, 1]);
        let last = &report.sales[3];
        assert_eq!((last.matched, last.unmatched()), (1, 1));
        assert_eq!((last.fees.tax, last.unmatched_fees.tax), (0, 1));
        assert_eq!(crate::trade_calculator::cents_share(1, 1, 2), 0);
        assert_eq!(crate::trade_calculator::cents_share(3, 1, 2), 2);
        assert_eq!(crate::trade_calculator::cents_share(100, 1, 3), 33);
        assert_eq!(crate::trade_calculator::cents_share(-5, 1, 2), -2);
        assert_eq!(crate::trade_calculator::isk_cents(0.125), Some(12));
        assert_eq!(crate::trade_calculator::isk_cents(0.375), Some(38));
        assert_eq!(crate::trade_calculator::sales_tax_cents(119_900, 0), 8_992);
        assert_eq!(crate::trade_calculator::sales_tax_cents(100_000, 5), 3_375);
        conserved(&ledger, &report);
    }

    #[test]
    fn realized_trade_return_missing_purchase_history_is_unmatched_never_zero_cost() {
        let ledger = Ledger {
            fills: vec![buy(LYRA, 1, 10, 1, 100), sell(LYRA, 2, 20, 4, 130)],
            fees: vec![fee(LYRA, 9, FeeKind::SalesTax, 8, Some(2))],
            transfers: vec![],
        };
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
        assert!(
            t.realized() < t.received,
            "unmatched cash never becomes profit"
        );
        conserved(&ledger, &report);
    }

    #[test]
    fn realized_trade_return_pilots_never_pool_lots_without_a_recorded_move() {
        let mut ledger = Ledger {
            fills: vec![buy(LYRA, 1, 10, 2, 100), sell(ORION, 2, 20, 2, 130)],
            fees: vec![],
            transfers: vec![],
        };
        let report = reconcile(&ledger);
        let t = report.totals(&both());
        assert_eq!(t.realized(), 0, "Lyra's purchase cannot back Orion's sale");
        assert_eq!(t.unmatched_units, 2);
        assert_eq!(report.lots(LYRA, TRIT).map(|l| l.units).sum::<i64>(), 2);
        assert_eq!(report.sales[0].cover, vec![(LYRA, 2)]);

        // An explicit move reconciles it at Lyra's cost, just before the sale.
        let mut state = TradeState::default();
        state.adopt(ledger.clone());
        let t1 = state.cover(LYRA, ORION, 2).unwrap();
        assert_eq!((t1.units, t1.at, t1.type_id), (2, 20, TRIT));
        assert!(state.cover(ORION, ORION, 2).is_none());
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
        let ledger = Ledger {
            fills: vec![buy(LYRA, 1, 10, 1, 100), sell(ORION, 2, 20, 3, 130)],
            fees: vec![],
            transfers: vec![Transfer {
                id: 4,
                from: LYRA,
                to: ORION,
                type_id: TRIT,
                units: 3,
                sale: 2,
                at: 20,
            }],
        };
        let report = reconcile(&ledger);
        assert_eq!(report.moves[0].covered, 1);
        assert_eq!(report.sales[0].matched, 1);
        assert_eq!(report.sales[0].unmatched(), 2);
    }

    #[test]
    fn realized_trade_return_cancelled_order_fee_and_unrelated_transfers_stay_out() {
        // A sell order fills 3 of 10, then is cancelled. Its broker fee
        // names no transaction; a donation and a corporation trade are
        // not this pilot's trades at all.
        let mut corp = sell(LYRA, 3, 30, 5, 200);
        corp.personal = false;
        let ledger = Ledger {
            fills: vec![buy(LYRA, 1, 10, 10, 100), sell(LYRA, 2, 20, 3, 130), corp],
            fees: vec![
                fee(LYRA, 8, FeeKind::Broker, 39, None),
                fee(LYRA, 9, FeeKind::SalesTax, 4, Some(3)),
            ],
            transfers: vec![],
        };
        let report = reconcile(&ledger);
        let t = report.totals(&both());
        assert_eq!(t.realized(), 3 * 3_000);
        assert_eq!(t.open_units, 7, "cancelled units stay open at cost");
        assert_eq!(t.open_cost, 70_000);
        assert_eq!((t.unassigned.broker, t.unassigned.tax), (3_900, 400));
        assert_eq!(t.unassigned_lines, 2);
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
        let ledger = Ledger {
            fills: vec![buy(LYRA, 1, 10, 2, 100), sell(LYRA, 2, 20, 1, 130)],
            fees: vec![fee(LYRA, 9, FeeKind::Broker, 3, Some(1))],
            transfers: vec![],
        };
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
            ..Default::default()
        }
    }

    fn held(units: i64, isk: i64) -> Report {
        reconcile(&Ledger {
            fills: vec![buy(LYRA, 1, 10, units, isk)],
            ..Default::default()
        })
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
        let even = r.break_even.unwrap();
        assert!(even > r.price, "break-even sits above the proposed price");
        let at = |p| sell_net(SaleFees::default(), p, 10).unwrap() - 105_000;
        assert!(at(even) >= 0 && at(even - 1) < 0);
        assert!(!out[0].ranked());
    }

    #[test]
    fn realized_trade_return_worth_moves_rank_by_impact_then_idle_then_expiry() {
        let report = reconcile(&Ledger {
            fills: vec![buy(LYRA, 1, 10, 300, 50)],
            ..Default::default()
        });
        let mut a = order(70, false, 130.0, 100);
        let mut b = order(71, false, 140.0, 100);
        b.issued = "2026-11-20T00:00:00Z".into();
        let c = order(72, false, 150.0, 100);
        a.issued = "2026-11-25T00:00:00Z".into();
        let book = [rival(80, false, 120.0, 10, JITA)];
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
        let book = [rival(80, false, 120.0, 50, JITA)];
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
    fn realized_trade_return_buy_orders_need_a_resale_ask_and_respect_expiry() {
        let report = Report::default();
        let mut mine = [order(70, true, 90.0, 100)];
        let bids = [rival(80, true, 95.0, 50, JITA)];
        let out = one(&mine, &bids, true, &report);
        assert!(matches!(out[0].verdict, Verdict::NoExit(r) if r.price == 9_501));
        let book = [
            rival(80, true, 95.0, 50, JITA),
            rival(81, false, 130.0, 10, JITA),
        ];
        let out = one(&mine, &book, true, &report);
        let Verdict::Worth(r) = out[0].verdict else {
            panic!("expected a ranked bid, got {:?}", out[0].verdict);
        };
        assert!(r.impact.unwrap() > 0 && r.break_even.unwrap() >= r.price);
        let thin = [
            rival(80, true, 95.0, 50, JITA),
            rival(81, false, 99.0, 10, JITA),
        ];
        assert!(matches!(
            one(&mine, &thin, true, &report)[0].verdict,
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
        // duplicate replays and fees conserves every cent, and a pilot's
        // matched units never exceed what that pilot bought.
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
                        ..fee(owner, 100 + id, FeeKind::SalesTax, 0, Some(id))
                    });
                }
            }
            let mut replay = ledger.clone();
            replay.fills.extend(ledger.fills.iter().rev().cloned());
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
                let matched: i64 = report
                    .sales
                    .iter()
                    .filter(|s| s.owner == owner)
                    .map(|s| s.matched)
                    .sum();
                let open: i64 = report.lots(owner, TRIT).map(|l| l.units).sum();
                assert_eq!(matched + open, bought, "lots conserve units per pilot");
            }
        }
    }

    #[test]
    fn realized_trade_return_removed_pilot_leaves_no_rows_or_pending_cover() {
        let mut state = TradeState::default();
        state.adopt(Ledger {
            fills: vec![buy(LYRA, 1, 10, 2, 100), sell(ORION, 2, 20, 2, 130)],
            fees: vec![fee(LYRA, 9, FeeKind::Broker, 1, None)],
            transfers: vec![],
        });
        state.excluded.insert(LYRA);
        state.action = Some(Action::Cover {
            from: LYRA,
            to: ORION,
            sale: 2,
        });
        state.remove(LYRA);
        assert!(state.action.is_none());
        assert!(state.excluded.is_empty());
        assert!(state.ledger.fills.iter().all(|f| f.owner != LYRA));
        assert!(state.ledger.fees.is_empty());
        assert!(state.report().open.is_empty());
    }
}
