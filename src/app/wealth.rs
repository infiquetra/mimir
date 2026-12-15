//! Where did my money go? Reconcile two dated local views of the selected
//! pilots' wallet cash, buy-order escrow and Pantry holdings (#690).
//!
//! Every ISK figure is held in hundredths, so the components always add up
//! to the change shown. A pilot source counted in only one of the two views
//! lands in the coverage component, never in a gain or loss. A type without
//! a mark is unquoted: it is never treated as worth nothing, and value that
//! moves in or out of quotation lands in the unquoted remainder.

use std::collections::{BTreeMap, BTreeSet};

use super::basket::{Hub, HUBS};
use super::coverage::denied;
use super::state::AppState;
use crate::esi::endpoints::basket::MAX_TYPES;
use crate::esi::models::CharacterOrder;
use crate::industry_dag::make_vs_buy::basket::Snapshot as Quotes;
use crate::storage::coverage::{Source, Status};
pub use crate::storage::wealth::{
    Basis, Line, Owner, Snapshot, DEFAULT_RETAINED, RETENTION_CHOICES,
};

/// Hundredths of ISK, rounded half away from zero. Non-finite input has
/// no value at all rather than a value of zero.
pub fn cents(isk: f64) -> Option<i64> {
    let scaled = (isk * 100.0).round();
    scaled.is_finite().then_some(scaled as i64)
}

/// Value of `units` at a validated mark. Symmetric in sign, so a quantity
/// that leaves and returns values the same both ways.
fn value(units: i64, price: f64) -> i64 {
    cents(units as f64 * price).unwrap_or(0)
}

/// One source of a pilot's wealth.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Bucket {
    Cash,
    Holdings,
    Orders,
}

impl Bucket {
    pub const ALL: [Self; 3] = [Self::Cash, Self::Holdings, Self::Orders];

    pub fn label(self) -> &'static str {
        match self {
            Self::Cash => "Wallet",
            Self::Holdings => "Holdings",
            Self::Orders => "Market orders",
        }
    }

    fn basis(self, owner: &Owner) -> Basis {
        match self {
            Self::Cash => owner.cash,
            Self::Holdings => owner.holdings,
            Self::Orders => owner.orders,
        }
    }
}

/// The components of a net-worth change. They always sum to the total.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Part {
    Cash,
    Escrow,
    Quantity,
    Price,
    Transfers,
    Coverage,
    Unquoted,
}

impl Part {
    pub const ALL: [Self; 7] = [
        Self::Cash,
        Self::Escrow,
        Self::Quantity,
        Self::Price,
        Self::Transfers,
        Self::Coverage,
        Self::Unquoted,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Cash => "Wallet cash",
            Self::Escrow => "Buy-order escrow",
            Self::Quantity => "Quantity changes",
            Self::Price => "Price movement",
            Self::Transfers => "Moved between pilots",
            Self::Coverage => "Coverage changes",
            Self::Unquoted => "Unquoted remainder",
        }
    }
}

/// How one type contributed. Units are every unit counted in each view;
/// `moved` units changed hands between pilots counted in both views.
#[derive(Clone, Debug, PartialEq)]
pub struct TypeTrace {
    pub type_id: i64,
    pub before_units: i64,
    pub after_units: i64,
    pub before_price: Option<f64>,
    pub after_price: Option<f64>,
    pub quantity: i64,
    pub price: i64,
    pub unquoted: i64,
    pub coverage: i64,
    pub moved: i64,
}

impl TypeTrace {
    fn weight(&self) -> i64 {
        [self.quantity, self.price, self.unquoted, self.coverage]
            .iter()
            .fold(0_i64, |sum, v| sum.saturating_add(v.saturating_abs()))
    }
}

/// A pilot source counted in one view and not the other. `None` means the
/// pilot was not part of that view at all.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CoverageChange {
    pub owner: i64,
    pub bucket: Bucket,
    pub before: Option<Basis>,
    pub after: Option<Basis>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reconciliation {
    pub before_total: i64,
    pub after_total: i64,
    pub parts: BTreeMap<Part, i64>,
    /// Every unit that changed hands between selected pilots.
    pub moved_units: i64,
    /// Value of the moved units that had a mark. Never part of the change.
    pub moved_value: i64,
    /// Moved units of types with no mark in either view. They have no
    /// value at all here, which is different from a value of zero.
    pub moved_unquoted: i64,
    pub types: Vec<TypeTrace>,
    pub changes: Vec<CoverageChange>,
    /// Sources left out of both views. They cannot explain any change.
    pub untracked: Vec<(i64, Bucket)>,
    pub unquoted_types: usize,
    pub unquoted_units: i64,
    pub excluded_units: i64,
}

impl Reconciliation {
    pub fn total(&self) -> i64 {
        self.after_total.saturating_sub(self.before_total)
    }

    pub fn part(&self, part: Part) -> i64 {
        self.parts.get(&part).copied().unwrap_or(0)
    }

    /// Coverage changed between the views, so part of the change is not a
    /// gain or loss.
    pub fn degraded(&self) -> bool {
        !self.changes.is_empty()
    }
}

fn owners(s: &Snapshot) -> BTreeMap<i64, &Owner> {
    s.owners.iter().map(|o| (o.character_id, o)).collect()
}

fn included(owners: &BTreeMap<i64, &Owner>, id: i64, bucket: Bucket) -> bool {
    owners.get(&id).is_some_and(|o| bucket.basis(o).included())
}

/// Units per type in one view: every counted unit, the comparable subset,
/// and the comparable subset per owner.
#[derive(Default)]
struct Units {
    full: BTreeMap<i64, i64>,
    comparable: BTreeMap<i64, i64>,
    owned: BTreeMap<(i64, i64), i64>,
}

fn units(s: &Snapshot, comparable: &BTreeSet<(i64, Bucket)>) -> Units {
    let own = owners(s);
    let mut out = Units::default();
    for line in &s.lines {
        let held = if included(&own, line.owner, Bucket::Holdings) {
            line.held
        } else {
            0
        };
        let listed = if included(&own, line.owner, Bucket::Orders) {
            line.listed
        } else {
            0
        };
        let full = out.full.entry(line.type_id).or_default();
        *full = full.saturating_add(held).saturating_add(listed);
        let mut shared = 0_i64;
        if comparable.contains(&(line.owner, Bucket::Holdings)) {
            shared = shared.saturating_add(held);
        }
        if comparable.contains(&(line.owner, Bucket::Orders)) {
            shared = shared.saturating_add(listed);
        }
        let entry = out.comparable.entry(line.type_id).or_default();
        *entry = entry.saturating_add(shared);
        let entry = out.owned.entry((line.owner, line.type_id)).or_default();
        *entry = entry.saturating_add(shared);
    }
    out
}

fn quoted(s: &Snapshot, kind: i64) -> Option<f64> {
    s.prices
        .get(&kind)
        .copied()
        .filter(|p| p.is_finite() && *p > 0.0)
}

/// Net worth of one view: included cash and escrow plus every quoted unit.
/// Unquoted units are left out rather than counted as zero.
pub fn net_worth(s: &Snapshot) -> i64 {
    let mut total = 0_i64;
    for o in &s.owners {
        if o.cash.included() {
            total = total.saturating_add(o.balance);
        }
        if o.orders.included() {
            total = total.saturating_add(o.escrow);
        }
    }
    for (kind, count) in units(s, &BTreeSet::new()).full {
        if let Some(price) = quoted(s, kind) {
            total = total.saturating_add(value(count, price));
        }
    }
    total
}

/// Explain the change from `before` to `after` component by component.
pub fn reconcile(before: &Snapshot, after: &Snapshot) -> Reconciliation {
    let (a, b) = (owners(before), owners(after));
    let pilots: BTreeSet<i64> = a.keys().chain(b.keys()).copied().collect();
    let mut comparable = BTreeSet::new();
    let mut changes = Vec::new();
    let mut untracked = Vec::new();
    let mut parts: BTreeMap<Part, i64> = Part::ALL.iter().map(|p| (*p, 0)).collect();
    let mut add = |part: Part, amount: i64| {
        let entry = parts.entry(part).or_default();
        *entry = entry.saturating_add(amount);
    };

    for &id in &pilots {
        for bucket in Bucket::ALL {
            let was = a.get(&id).map(|o| bucket.basis(o));
            let now = b.get(&id).map(|o| bucket.basis(o));
            let (in_a, in_b) = (
                was.is_some_and(Basis::included),
                now.is_some_and(Basis::included),
            );
            if in_a && in_b {
                comparable.insert((id, bucket));
            } else if in_a || in_b {
                changes.push(CoverageChange {
                    owner: id,
                    bucket,
                    before: was,
                    after: now,
                });
            } else {
                untracked.push((id, bucket));
            }
            let money = |s: &BTreeMap<i64, &Owner>, present: bool| -> i64 {
                match (present, bucket, s.get(&id)) {
                    (true, Bucket::Cash, Some(o)) => o.balance,
                    (true, Bucket::Orders, Some(o)) => o.escrow,
                    _ => 0,
                }
            };
            let delta = money(&b, in_b).saturating_sub(money(&a, in_a));
            match bucket {
                Bucket::Holdings => {}
                _ if !(in_a && in_b) => add(Part::Coverage, delta),
                Bucket::Cash => add(Part::Cash, delta),
                Bucket::Orders => add(Part::Escrow, delta),
            }
        }
    }

    let (ua, ub) = (units(before, &comparable), units(after, &comparable));
    let kinds: BTreeSet<i64> = ua.full.keys().chain(ub.full.keys()).copied().collect();
    let mut types = Vec::new();
    let (mut moved_units, mut moved_value, mut moved_unquoted) = (0_i64, 0_i64, 0_i64);
    for kind in kinds {
        let get = |m: &BTreeMap<i64, i64>| m.get(&kind).copied().unwrap_or(0);
        let (qa, qb) = (get(&ua.comparable), get(&ub.comparable));
        let (fa, fb) = (get(&ua.full), get(&ub.full));
        let (pa, pb) = (quoted(before, kind), quoted(after, kind));
        let at = |q: i64, p: Option<f64>| p.map_or(0, |p| value(q, p));
        let shared = at(qb, pb).saturating_sub(at(qa, pa));
        let step = qb.saturating_sub(qa);
        let (quantity, price, unquoted) = match (pa, pb) {
            (Some(pa), Some(_)) => {
                let quantity = value(step, pa);
                (quantity, shared.saturating_sub(quantity), 0)
            }
            (Some(p), None) | (None, Some(p)) => {
                let quantity = value(step, p);
                (quantity, 0, shared.saturating_sub(quantity))
            }
            (None, None) => (0, 0, 0),
        };
        let coverage = at(fb, pb)
            .saturating_sub(at(qb, pb))
            .saturating_sub(at(fa, pa).saturating_sub(at(qa, pa)));

        // Units one selected pilot gave up and another gained.
        let (mut gained, mut given) = (0_i64, 0_i64);
        for &id in &pilots {
            let held = |u: &Units| u.owned.get(&(id, kind)).copied().unwrap_or(0);
            let delta = held(&ub).saturating_sub(held(&ua));
            if delta > 0 {
                gained = gained.saturating_add(delta);
            } else {
                given = given.saturating_add(delta.saturating_neg());
            }
        }
        let moved = gained.min(given);
        moved_units = moved_units.saturating_add(moved);
        match pb.or(pa) {
            Some(mark) => moved_value = moved_value.saturating_add(value(moved, mark)),
            None => moved_unquoted = moved_unquoted.saturating_add(moved),
        }

        add(Part::Quantity, quantity);
        add(Part::Price, price);
        add(Part::Unquoted, unquoted);
        add(Part::Coverage, coverage);
        if quantity != 0 || price != 0 || unquoted != 0 || coverage != 0 || moved != 0 {
            types.push(TypeTrace {
                type_id: kind,
                before_units: fa,
                after_units: fb,
                before_price: pa,
                after_price: pb,
                quantity,
                price,
                unquoted,
                coverage,
                moved,
            });
        }
    }
    types.sort_by(|x, y| {
        y.weight()
            .cmp(&x.weight())
            .then(y.moved.cmp(&x.moved))
            .then(x.type_id.cmp(&y.type_id))
    });

    let full_after = units(after, &BTreeSet::new()).full;
    let unquoted: Vec<i64> = full_after
        .iter()
        .filter(|(kind, count)| **count > 0 && quoted(after, **kind).is_none())
        .map(|(_, count)| *count)
        .collect();
    let reconciliation = Reconciliation {
        before_total: net_worth(before),
        after_total: net_worth(after),
        parts,
        moved_units,
        moved_value,
        moved_unquoted,
        types,
        changes,
        untracked,
        unquoted_types: unquoted.len(),
        unquoted_units: unquoted.iter().fold(0_i64, |s, v| s.saturating_add(*v)),
        excluded_units: after
            .owners
            .iter()
            .fold(0_i64, |s, o| s.saturating_add(o.excluded_units)),
    };
    debug_assert_eq!(
        reconciliation
            .parts
            .values()
            .fold(0_i64, |s, v| s.saturating_add(*v)),
        reconciliation.total(),
        "wealth components must add up to the change"
    );
    // No log here: the Wallet view reconciles on every frame.
    reconciliation
}

/// Lowest station sell price in a current, complete hub book.
pub fn mark(quotes: &Quotes, kind: i64, now: i64) -> Option<(f64, i64)> {
    let book = quotes.book(quotes.destination, kind, now).ok()?;
    book.orders
        .iter()
        .filter(|o| {
            !o.is_buy_order
                && o.type_id == kind
                && o.location_id == quotes.destination.station
                && o.volume_remain > 0
                && o.price.is_finite()
                && o.price > 0.0
        })
        .map(|o| o.price)
        .min_by(f64::total_cmp)
        .map(|price| (price, book.observed_at))
}

/// Seconds a personal order list stays current: the ESI cache time of
/// the character orders route.
pub const ORDERS_CURRENT: i64 = 1_200;

/// Whether a pilot's Pantry holdings can be counted, and when they were
/// observed. A saved status is trusted only while it is current: an
/// expired, pending or retrying asset read is out of date, never included.
fn holdings_basis(state: &AppState, owner: i64) -> (Basis, Option<i64>) {
    let Some(pantry) = state.pantry.as_ready() else {
        return (Basis::NotObserved, None);
    };
    if pantry.step_up_character_ids.contains(&owner) {
        return (Basis::Denied, None);
    }
    let seeded = state.demo
        && !state
            .coverage
            .records
            .contains_key(&(owner, Source::Assets));
    let basis = if seeded || state.source_current(owner, Source::Assets) {
        Basis::Included
    } else if !state
        .coverage
        .records
        .contains_key(&(owner, Source::Assets))
    {
        Basis::NotObserved
    } else {
        match state.coverage_status(owner, Source::Assets) {
            status if denied(status) => Basis::Denied,
            Status::Partial => Basis::Partial,
            Status::Failed | Status::Offline => Basis::NotObserved,
            _ => Basis::Stale,
        }
    };
    match (basis, pantry.observed.get(&owner)) {
        (Basis::Included, Some(&at)) => (Basis::Included, Some(at)),
        (Basis::Included, None) => (Basis::NotObserved, None),
        (other, _) => (other, None),
    }
}

fn cash(state: &AppState, owner: i64) -> Option<i64> {
    let active = state
        .wallet
        .as_ready()
        .filter(|_| state.active_character_id == Some(owner))
        .map(|w| w.balance);
    active
        .or_else(|| state.summaries.get(&owner).and_then(|s| s.balance))
        .and_then(cents)
}

fn issued(order: &CharacterOrder) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(&order.issued)
        .ok()
        .map(|t| t.timestamp())
}

fn listing(order: &CharacterOrder) -> bool {
    !order.is_buy_order && order.type_id > 0 && order.volume_remain > 0
}

/// Orders are only known for the active pilot's loaded market view.
/// Corporation orders draw on a corporation wallet and are left out.
///
/// Live listings are summed with held units only when the two views agree
/// in time: the order list must be current and no older than the asset
/// view (a listing cancelled in between would sit in both), and every
/// listing of a held type must predate the asset view (a newer listing
/// may still be counted as held). Otherwise the orders are isolated in
/// coverage. `held` is the asset observation time and the held types.
fn orders<'a>(
    state: &'a AppState,
    owner: i64,
    held: Option<(i64, &BTreeSet<i64>)>,
    now: i64,
) -> (Basis, Vec<&'a CharacterOrder>) {
    let Some(market) = state.market.as_ready().filter(|m| {
        state.active_character_id == Some(owner) && m.selection.character_id == Some(owner)
    }) else {
        return (Basis::NotObserved, Vec::new());
    };
    let data = match &market.character_orders {
        Ok(data) if data.truncated => return (Basis::Partial, Vec::new()),
        Ok(data) => data,
        Err(e) if e.needs_reauthorize => return (Basis::Denied, Vec::new()),
        Err(_) => return (Basis::NotObserved, Vec::new()),
    };
    let open: Vec<&CharacterOrder> = data.orders.iter().filter(|o| !o.is_corporation).collect();
    // Demo orders are seeded together with the demo hangars.
    if state.demo {
        return (Basis::Included, open);
    }
    let Some(seen) = state.wealth.orders_seen.filter(|(id, _)| *id == owner) else {
        return (Basis::NotObserved, Vec::new());
    };
    let at = seen.1;
    if at > now || now.saturating_sub(at) > ORDERS_CURRENT {
        return (Basis::Stale, Vec::new());
    }
    if let Some((held_at, kinds)) = held {
        let overlaps = open
            .iter()
            .filter(|o| listing(o) && kinds.contains(&o.type_id))
            .any(|o| at < held_at || issued(o).is_none_or(|t| t > held_at));
        if overlaps {
            return (Basis::Conflict, Vec::new());
        }
    }
    (Basis::Included, open)
}

/// The pilots, cash, escrow and units a snapshot taken now would hold,
/// before any mark. Nothing from an excluded source is copied.
fn view(state: &AppState, now: i64) -> Option<(Vec<Owner>, Vec<Line>)> {
    let selected: Vec<i64> = state
        .characters
        .iter()
        .map(|c| c.character_id)
        .filter(|id| !state.wealth.excluded.contains(id))
        .collect();
    if selected.is_empty() || now <= 0 {
        return None;
    }
    let holdings = state
        .pantry
        .as_ready()
        .map(|p| crate::pantry::indexer::wealth_holdings(&p.items))
        .unwrap_or_default();
    let mut owners = Vec::new();
    let mut lines: BTreeMap<(i64, i64, i64), (i64, i64)> = BTreeMap::new();
    for &id in &selected {
        let balance = cash(state, id);
        let (held, observed_at) = holdings_basis(state, id);
        let kinds: BTreeSet<i64> = holdings
            .units
            .iter()
            .filter(|((owner, _, _), count)| *owner == id && **count > 0)
            .map(|((_, kind, _), _)| *kind)
            .collect();
        let (listed, open) = orders(state, id, observed_at.map(|at| (at, &kinds)), now);
        let mut escrow = 0_i64;
        for order in &open {
            if order.is_buy_order {
                let held = order.escrow.and_then(cents).filter(|v| *v > 0);
                escrow = escrow.saturating_add(held.unwrap_or(0));
            } else if listing(order) {
                let entry = lines
                    .entry((id, order.type_id, order.location_id))
                    .or_default();
                entry.1 = entry.1.saturating_add(order.volume_remain);
            }
        }
        owners.push(Owner {
            character_id: id,
            cash: if balance.is_some() {
                Basis::Included
            } else {
                Basis::NotObserved
            },
            holdings: held,
            orders: listed,
            balance: balance.unwrap_or(0),
            escrow,
            observed_at,
            excluded_units: if held.included() {
                holdings.excluded.get(&id).copied().unwrap_or(0)
            } else {
                0
            },
        });
    }
    for (&(id, kind, place), &count) in &holdings.units {
        if owners
            .iter()
            .any(|o| o.character_id == id && o.holdings.included())
        {
            let entry = lines.entry((id, kind, place)).or_default();
            entry.0 = entry.0.saturating_add(count);
        }
    }
    let lines = lines
        .into_iter()
        .filter(|(_, (held, listed))| held.saturating_add(*listed) > 0)
        .map(|((owner, type_id, place), (held, listed))| Line {
            owner,
            type_id,
            place,
            held,
            listed,
        })
        .collect();
    Some((owners, lines))
}

/// Build a dated view of the selected pilots from data already in memory.
/// Nothing from an excluded source is copied. Returns `None` without any
/// selected pilot.
pub fn capture(state: &AppState, quotes: Option<&Quotes>, now: i64) -> Option<Snapshot> {
    let (owners, lines) = view(state, now)?;
    let mut prices = BTreeMap::new();
    let mut priced_at: Option<i64> = None;
    if let Some(quotes) = quotes {
        let kinds: BTreeSet<i64> = lines.iter().map(|l| l.type_id).collect();
        for kind in kinds {
            if let Some((price, at)) = mark(quotes, kind, now) {
                prices.insert(kind, price);
                priced_at = Some(priced_at.map_or(at, |p| p.min(at)));
            }
        }
    }
    let hub = quotes
        .and_then(|q| HUBS.iter().find(|h| h.destination == q.destination))
        .unwrap_or(&state.wealth.hub)
        .system
        .to_owned();
    tracing::debug!(
        owners = owners.len(),
        lines = lines.len(),
        quoted = prices.len(),
        "[WALLET] captured wealth snapshot"
    );
    Some(Snapshot {
        id: 0,
        taken_at: now,
        hub,
        priced_at,
        owners,
        lines,
        prices,
    })
}

/// Types to quote for a snapshot taken now: every eligible held unit and
/// every counted personal listing, ranked together by value in the newest
/// view and then by units, and only then capped at one market request
/// batch. A stack listed in full is therefore quoted like a held one.
pub fn quote_types(state: &AppState, now: i64) -> Vec<i64> {
    let Some((_, lines)) = view(state, now) else {
        return Vec::new();
    };
    let mut units: BTreeMap<i64, i64> = BTreeMap::new();
    for line in &lines {
        let entry = units.entry(line.type_id).or_default();
        *entry = entry.saturating_add(line.units());
    }
    let worth = |kind: i64| {
        state.wealth.history.last().map_or(0, |s| {
            let count = s
                .lines
                .iter()
                .filter(|l| l.type_id == kind)
                .fold(0_i64, |sum, l| sum.saturating_add(l.units()));
            quoted(s, kind).map_or(0, |p| value(count, p))
        })
    };
    let mut ranked: Vec<(i64, i64, i64)> = units
        .into_iter()
        .map(|(kind, count)| (worth(kind), count, kind))
        .collect();
    ranked.sort_by(|x, y| y.0.cmp(&x.0).then(y.1.cmp(&x.1)).then(x.2.cmp(&y.2)));
    ranked.truncate(MAX_TYPES);
    ranked.into_iter().map(|(_, _, kind)| kind).collect()
}

/// Explicit pilot actions, drained by the shell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Capture,
    Forget(i64),
    Clear,
    Retain(usize),
}

/// A pending market request for marks. Dropping it aborts the worker.
#[derive(Debug)]
pub(crate) struct Quoting {
    pub rx: tokio::sync::oneshot::Receiver<Quotes>,
    pub task: tokio::task::JoinHandle<()>,
}

impl Drop for Quoting {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug)]
pub struct WealthState {
    /// Retained snapshots, oldest first.
    pub history: Vec<Snapshot>,
    /// Live history has been read from local storage.
    pub loaded: bool,
    pub retained: usize,
    pub before: Option<i64>,
    pub after: Option<i64>,
    /// Linked pilots the pilot chose to leave out of new snapshots.
    pub excluded: BTreeSet<i64>,
    pub hub: Hub,
    pub action: Option<Action>,
    /// A destructive action waiting for a second, explicit click.
    pub confirm: Option<Action>,
    pub notice: Option<&'static str>,
    pub(crate) quoting: Option<Quoting>,
    /// Pilot and time of the personal order list now in the market view.
    pub(crate) orders_seen: Option<(i64, i64)>,
    /// Pilots whose stored history must go but whose purge has not yet
    /// committed. Every load hides them until it does.
    pub(crate) purging: BTreeSet<i64>,
    /// Earliest time to retry a purge that did not commit.
    pub(crate) retry_at: i64,
    next_id: i64,
}

impl Default for WealthState {
    fn default() -> Self {
        Self {
            history: Vec::new(),
            loaded: false,
            retained: DEFAULT_RETAINED,
            before: None,
            after: None,
            excluded: BTreeSet::new(),
            hub: HUBS[0],
            action: None,
            confirm: None,
            notice: None,
            quoting: None,
            orders_seen: None,
            purging: BTreeSet::new(),
            retry_at: 0,
            next_id: 1,
        }
    }
}

impl WealthState {
    pub fn quoting(&self) -> bool {
        self.quoting.is_some()
    }

    /// A stored purge is still waiting to commit.
    pub fn purge_pending(&self) -> bool {
        !self.purging.is_empty()
    }

    /// Drop any pending market request. Its marks can then never land, so
    /// a late answer cannot capture into history that changed meanwhile.
    pub fn cancel_quotes(&mut self) {
        if self.quoting.take().is_some() {
            tracing::debug!("[WALLET] cancelled pending wealth marks");
        }
    }

    /// Remember when the active pilot's personal orders were observed.
    pub fn saw_orders(&mut self, data: &super::state::MarketData, now: i64) {
        self.orders_seen = data
            .selection
            .character_id
            .filter(|_| data.character_orders.is_ok())
            .map(|id| (id, now));
    }

    /// Include or leave out a linked pilot. A changed selection cancels a
    /// pending capture made for the old one.
    pub fn set_included(&mut self, owner: i64, include: bool) {
        let changed = if include {
            self.excluded.remove(&owner)
        } else {
            self.excluded.insert(owner)
        };
        if changed {
            self.cancel_quotes();
        }
    }

    /// Views that can end a comparison: any but the oldest.
    pub fn end_choices(&self) -> &[Snapshot] {
        self.history.get(1..).unwrap_or_default()
    }

    /// Views that can start a comparison ending at `after`.
    pub fn start_choices(&self, after: i64) -> &[Snapshot] {
        let end = self.history.iter().position(|s| s.id == after).unwrap_or(0);
        &self.history[..end]
    }

    /// The pair to compare: the chosen views when they form a valid pair,
    /// otherwise the newest view and the one before it.
    pub fn pair(&self) -> Option<(&Snapshot, &Snapshot)> {
        let find = |id: Option<i64>| id.and_then(|id| self.history.iter().position(|s| s.id == id));
        let after = find(self.after)
            .filter(|&a| a > 0)
            .unwrap_or(self.history.len().checked_sub(1)?);
        let before = find(self.before)
            .filter(|&b| b < after)
            .or(after.checked_sub(1))?;
        Some((&self.history[before], &self.history[after]))
    }

    /// Keep a view in memory only (demo mode) under the same limit.
    pub fn record(&mut self, mut snapshot: Snapshot) {
        snapshot.id = self.next_id;
        self.next_id += 1;
        self.history.push(snapshot);
        self.history.sort_by_key(|s| (s.taken_at, s.id));
        self.prune();
        self.before = None;
        self.after = None;
    }

    /// Replace history with what storage returned, hiding every pilot whose
    /// purge has not committed yet.
    pub(crate) fn adopt(&mut self, mut history: Vec<Snapshot>) {
        for owner in &self.purging {
            for snapshot in &mut history {
                snapshot.forget(*owner);
            }
        }
        history.retain(|s| !s.owners.is_empty());
        self.history = history;
    }

    pub fn prune(&mut self) {
        let extra = self.history.len().saturating_sub(self.retained);
        self.history.drain(..extra);
    }

    /// Drop a pilot's contributions from memory: its rows, any view left
    /// without pilots, and any pending confirmation that named it. The
    /// pilot's include choice is kept, so a forgotten pilot that was left
    /// out stays left out.
    pub fn forget(&mut self, owner: i64) {
        for snapshot in &mut self.history {
            snapshot.forget(owner);
        }
        self.history.retain(|s| !s.owners.is_empty());
        if matches!(self.confirm, Some(Action::Forget(id)) if id == owner) {
            self.confirm = None;
        }
        if matches!(self.action, Some(Action::Forget(id)) if id == owner) {
            self.action = None;
        }
        tracing::debug!("[WALLET] dropped one pilot from wealth history");
    }

    /// A pilot left the roster: forget it, drop its include choice and
    /// order time, and cancel any capture that could still include it.
    pub fn remove(&mut self, owner: i64) {
        self.forget(owner);
        self.excluded.remove(&owner);
        if self.orders_seen.is_some_and(|(id, _)| id == owner) {
            self.orders_seen = None;
        }
        self.cancel_quotes();
    }

    /// Mode switch: start over, but keep purges that have not committed.
    pub fn reset(&mut self) {
        let purging = std::mem::take(&mut self.purging);
        let retry_at = self.retry_at;
        *self = Self {
            purging,
            retry_at,
            ..Self::default()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::coverage::complete;
    use crate::app::state::{
        CharacterOrdersData, CharacterSummary, LoadState, MarketData, MarketSelection,
    };
    use crate::esi::endpoints::basket::Book;
    use crate::esi::models::{CharacterOrder, RegionalOrder};
    use crate::pantry::{indexer::PantryItem, PantrySnapshot};
    use crate::storage::{coverage::Record, db, repositories, wealth as store};

    const LYRA: i64 = 90_000_001;
    const ORION: i64 = 90_000_002;
    const TRIT: i64 = 34;
    const PYE: i64 = 35;
    const JITA: i64 = 60_003_760;
    const NOW: i64 = 1_800_000_000;

    fn owner(id: i64, balance: i64) -> Owner {
        Owner {
            character_id: id,
            cash: Basis::Included,
            holdings: Basis::Included,
            orders: Basis::Included,
            balance,
            escrow: 0,
            observed_at: Some(1),
            excluded_units: 0,
        }
    }

    fn line(owner: i64, type_id: i64, held: i64) -> Line {
        Line {
            owner,
            type_id,
            place: JITA,
            held,
            listed: 0,
        }
    }

    fn snap(
        taken_at: i64,
        owners: Vec<Owner>,
        lines: Vec<Line>,
        prices: &[(i64, f64)],
    ) -> Snapshot {
        Snapshot {
            id: taken_at,
            taken_at,
            hub: "Jita".into(),
            priced_at: None,
            owners,
            lines,
            prices: prices.iter().copied().collect(),
        }
    }

    fn sum(r: &Reconciliation) -> i64 {
        r.parts.values().sum()
    }

    #[test]
    fn wealth_reconciliation_buy_transfer_and_price_rise_explain_every_isk() {
        // Buy 10 units for 100 ISK at the marked price.
        let start = snap(1, vec![owner(LYRA, 100_000), owner(ORION, 0)], vec![], &[]);
        let bought = snap(
            2,
            vec![owner(LYRA, 90_000), owner(ORION, 0)],
            vec![line(LYRA, TRIT, 10)],
            &[(TRIT, 10.0)],
        );
        let r = reconcile(&start, &bought);
        assert_eq!(r.total(), 0, "a purchase at the mark is not a loss");
        assert_eq!(r.part(Part::Cash), -10_000);
        assert_eq!(r.part(Part::Quantity), 10_000);
        assert_eq!(sum(&r), r.total());

        // Hand the stock to another selected pilot.
        let moved = snap(
            3,
            vec![owner(LYRA, 90_000), owner(ORION, 0)],
            vec![line(ORION, TRIT, 10)],
            &[(TRIT, 10.0)],
        );
        let r = reconcile(&bought, &moved);
        assert_eq!(r.total(), 0);
        assert!(Part::ALL.iter().all(|p| r.part(*p) == 0), "{r:?}");
        assert_eq!((r.moved_units, r.moved_value), (10, 10_000));

        // The mark rises by 2 ISK per unit.
        let rose = snap(
            4,
            vec![owner(LYRA, 90_000), owner(ORION, 0)],
            vec![line(ORION, TRIT, 10)],
            &[(TRIT, 12.0)],
        );
        let r = reconcile(&moved, &rose);
        assert_eq!(r.total(), 2_000);
        assert_eq!(r.part(Part::Price), 2_000);
        assert_eq!(r.part(Part::Quantity), 0);
        assert_eq!(r.types[0].type_id, TRIT);
        assert!(!r.degraded());
    }

    fn quotes(prices: &[(i64, f64)]) -> Quotes {
        let books = prices
            .iter()
            .map(|&(type_id, price)| {
                let ask = RegionalOrder {
                    type_id,
                    location_id: JITA,
                    price,
                    volume_remain: 1_000,
                    ..Default::default()
                };
                // A dearer ask and an elsewhere-station ask never set the mark.
                let dear = RegionalOrder {
                    price: price + 5.0,
                    ..ask.clone()
                };
                let away = RegionalOrder {
                    location_id: JITA + 1,
                    price: price / 2.0,
                    ..ask.clone()
                };
                let bid = RegionalOrder {
                    is_buy_order: true,
                    price: price * 2.0,
                    ..ask.clone()
                };
                let book = Book {
                    orders: vec![dear, ask, away, bid],
                    observed_at: NOW - 30,
                    expires_at: NOW + 300,
                    pages: 1,
                    expected: 1,
                    issue: None,
                };
                (type_id, book)
            })
            .collect();
        Quotes {
            destination: HUBS[0].destination,
            books,
        }
    }

    fn item(owner: i64, item_id: i64, type_id: i64, location: i64, quantity: i64) -> PantryItem {
        PantryItem {
            character_id: owner,
            item_id,
            type_id,
            location_id: location,
            location_flag: "Hangar".into(),
            location_type: if location == JITA { "station" } else { "item" }.into(),
            quantity,
            ..Default::default()
        }
    }

    fn record(owner: i64, status: Status) -> Record {
        Record {
            owner,
            source: Source::Assets,
            status,
            requested_at: NOW - 60,
            completed_at: NOW - 60,
            observed_at: complete(status).then_some(NOW - 60),
            expires_at: complete(status).then_some(NOW + 600),
            retry_at: None,
            etag: None,
            pages: 1,
            expected: Some(1),
            count: 1,
        }
    }

    /// Live-mode state with linked pilots, complete asset coverage, cached
    /// balances and the given Pantry items. Nothing here touches a database.
    fn state(pilots: &[i64], items: Vec<PantryItem>) -> AppState {
        let mut state = AppState::new(false);
        for &id in pilots {
            state.characters.push(repositories::CharacterRow {
                character_id: id,
                name: "Pilot".into(),
                ..Default::default()
            });
            state.summaries.insert(
                id,
                CharacterSummary {
                    balance: Some(1_000.0),
                    ..Default::default()
                },
            );
            state
                .coverage
                .records
                .insert((id, Source::Assets), record(id, Status::Complete));
        }
        state.active_character_id = pilots.first().copied();
        state.coverage.clock = Some(NOW);
        let mut pantry = PantrySnapshot::new(items, Vec::new());
        for &id in pilots {
            pantry.observed.insert(id, NOW - 60);
        }
        state.pantry = LoadState::Ready(pantry);
        state
    }

    fn orders(state: &mut AppState, owner: i64, orders: Vec<CharacterOrder>) {
        state.market = LoadState::Ready(MarketData {
            selection: MarketSelection {
                type_id: TRIT,
                type_name: "Tritanium".into(),
                region_id: HUBS[0].destination.region,
                character_id: Some(owner),
            },
            public_orders: Ok(Default::default()),
            history: Ok(Vec::new()),
            character_orders: Ok(CharacterOrdersData {
                orders,
                truncated: false,
            }),
        });
        state.wealth.orders_seen = Some((owner, NOW - 30));
    }

    fn rfc3339(at: i64) -> String {
        chrono::DateTime::from_timestamp(at, 0)
            .unwrap()
            .to_rfc3339()
    }

    /// Marks for exactly the types live quote selection asks for, as the
    /// shell's market request would return them.
    fn live_marks(state: &AppState, prices: &[(i64, f64)]) -> Quotes {
        let asked = quote_types(state, NOW);
        let known: Vec<(i64, f64)> = prices
            .iter()
            .copied()
            .filter(|(kind, _)| asked.contains(kind))
            .collect();
        quotes(&known)
    }

    #[test]
    fn wealth_reconciliation_split_stack_and_unidentified_location_are_neutral() {
        let marks = quotes(&[(TRIT, 5.0)]);
        let whole = state(&[LYRA], vec![item(LYRA, 1, TRIT, JITA, 10)]);
        let a = capture(&whole, Some(&marks), NOW).unwrap();
        assert_eq!(a.lines, vec![line(LYRA, TRIT, 10)]);
        assert_eq!(a.prices[&TRIT], 5.0, "lowest ask at the hub station");
        assert_eq!(a.priced_at, Some(NOW - 30));

        let split = state(
            &[LYRA],
            vec![item(LYRA, 2, TRIT, JITA, 4), item(LYRA, 3, TRIT, JITA, 6)],
        );
        let b = capture(&split, Some(&marks), NOW).unwrap();
        let r = reconcile(&a, &b);
        assert_eq!(r.total(), 0, "a split stack is the same stock");
        assert!(r.types.is_empty());

        // The stack moves into a container whose place cannot be identified.
        let lost = state(&[LYRA], vec![item(LYRA, 4, TRIT, 1_234_567_890_123, 10)]);
        let c = capture(&lost, Some(&marks), NOW).unwrap();
        assert_eq!(c.lines[0].place, 1_234_567_890_123);
        assert_eq!(net_worth(&c), net_worth(&a), "still valued");
        assert_eq!(reconcile(&b, &c).total(), 0);
    }

    #[test]
    fn wealth_reconciliation_newly_connected_pilot_is_coverage_not_gain() {
        let items = vec![
            item(LYRA, 1, TRIT, JITA, 10),
            item(ORION, 2, TRIT, JITA, 10),
        ];
        let marks = quotes(&[(TRIT, 10.0)]);
        let before = capture(&state(&[LYRA], items.clone()), Some(&marks), NOW).unwrap();
        assert!(before.lines.iter().all(|l| l.owner == LYRA));
        let after = capture(&state(&[LYRA, ORION], items), Some(&marks), NOW).unwrap();
        let r = reconcile(&before, &after);
        assert_eq!(r.total(), 100_000 + 10_000);
        assert_eq!(r.part(Part::Coverage), r.total());
        assert_eq!(r.part(Part::Quantity), 0);
        assert_eq!(r.part(Part::Cash), 0);
        assert!(r.degraded());
        assert_eq!(r.changes.len(), 2, "wallet and holdings arrived");
        assert!(r
            .changes
            .iter()
            .all(|c| c.owner == ORION && c.before.is_none()));
        assert!(r.untracked.contains(&(ORION, Bucket::Orders)));
    }

    #[test]
    fn wealth_reconciliation_partial_and_revoked_coverage_never_count_as_loss() {
        let items = vec![item(LYRA, 1, TRIT, JITA, 10), item(ORION, 2, PYE, JITA, 3)];
        let marks = quotes(&[(TRIT, 10.0), (PYE, 7.0)]);
        let full = state(&[LYRA, ORION], items.clone());
        let before = capture(&full, Some(&marks), NOW).unwrap();

        let mut degraded = state(&[LYRA, ORION], items);
        degraded
            .coverage
            .records
            .insert((LYRA, Source::Assets), record(LYRA, Status::Partial));
        degraded
            .coverage
            .records
            .insert((ORION, Source::Assets), record(ORION, Status::Revoked));
        let after = capture(&degraded, Some(&marks), NOW).unwrap();
        assert!(after.lines.is_empty(), "an excluded source is never copied");
        assert!(after.prices.is_empty());
        let r = reconcile(&before, &after);
        assert_eq!(r.total(), -(10_000 + 2_100));
        assert_eq!(r.part(Part::Coverage), r.total());
        for part in [Part::Quantity, Part::Price, Part::Unquoted, Part::Cash] {
            assert_eq!(r.part(part), 0, "{part:?}");
        }
        let holdings: Vec<_> = r
            .changes
            .iter()
            .map(|c| (c.owner, c.bucket, c.after))
            .collect();
        assert_eq!(
            holdings,
            vec![
                (LYRA, Bucket::Holdings, Some(Basis::Partial)),
                (ORION, Bucket::Holdings, Some(Basis::Denied)),
            ]
        );
        // A pilot without any Pantry observation is also not a loss.
        let mut unseen = state(&[LYRA, ORION], Vec::new());
        if let LoadState::Ready(p) = &mut unseen.pantry {
            p.observed.remove(&ORION);
        }
        let blind = capture(&unseen, Some(&marks), NOW).unwrap();
        assert_eq!(blind.owners[1].holdings, Basis::NotObserved);
    }

    #[test]
    fn wealth_reconciliation_unquoted_items_are_never_worth_zero() {
        let items = vec![item(LYRA, 1, TRIT, JITA, 10)];
        let blind = capture(&state(&[LYRA], items.clone()), None, NOW).unwrap();
        assert!(blind.prices.is_empty());
        assert_eq!(blind.lines[0].held, 10, "the units are still recorded");
        let priced = capture(&state(&[LYRA], items), Some(&quotes(&[(TRIT, 10.0)])), NOW).unwrap();
        let r = reconcile(&blind, &priced);
        assert_eq!(r.total(), 10_000);
        assert_eq!(r.part(Part::Unquoted), 10_000, "a new quote is not a gain");
        assert_eq!(r.part(Part::Quantity), 0);
        let back = reconcile(&priced, &blind);
        assert_eq!(
            back.part(Part::Unquoted),
            -10_000,
            "a lost quote is not a loss"
        );
        assert_eq!((back.unquoted_types, back.unquoted_units), (1, 10));

        // A truncated, expired or empty book never produces a mark.
        let mut broken = quotes(&[(TRIT, 10.0)]);
        broken.books.get_mut(&TRIT).unwrap().issue =
            Some(crate::esi::endpoints::basket::BookIssue::Limit);
        assert_eq!(mark(&broken, TRIT, NOW), None);
        assert_eq!(mark(&quotes(&[(TRIT, 10.0)]), TRIT, NOW + 301), None);
        let mut free = quotes(&[(TRIT, 10.0)]);
        for order in &mut free.books.get_mut(&TRIT).unwrap().orders {
            order.price = 0.0;
        }
        assert_eq!(mark(&free, TRIT, NOW), None);
        assert_eq!(cents(f64::NAN), None);
    }

    #[test]
    fn wealth_reconciliation_listed_stock_and_escrow_are_counted_once() {
        let marks = quotes(&[(TRIT, 10.0)]);
        let mut before = state(&[LYRA], vec![item(LYRA, 1, TRIT, JITA, 10)]);
        orders(&mut before, LYRA, Vec::new());
        let a = capture(&before, Some(&marks), NOW).unwrap();

        // The stack is listed for sale, and 200 ISK goes into a buy order.
        let mut after = state(&[LYRA], Vec::new());
        after.summaries.get_mut(&LYRA).unwrap().balance = Some(800.0);
        let sell = CharacterOrder {
            type_id: TRIT,
            location_id: JITA,
            price: 11.0,
            volume_remain: 10,
            ..Default::default()
        };
        let buy = CharacterOrder {
            type_id: PYE,
            location_id: JITA,
            is_buy_order: true,
            escrow: Some(200.0),
            ..Default::default()
        };
        let corp = CharacterOrder {
            is_corporation: true,
            escrow: Some(5_000.0),
            ..buy.clone()
        };
        let corp_sell = CharacterOrder {
            is_corporation: true,
            ..sell.clone()
        };
        orders(&mut after, LYRA, vec![sell, buy, corp, corp_sell]);
        let b = capture(&after, Some(&live_marks(&after, &[(TRIT, 10.0)])), NOW).unwrap();
        assert_eq!(b.lines.len(), 1);
        assert_eq!((b.lines[0].held, b.lines[0].listed), (0, 10));
        assert_eq!(b.owners[0].escrow, 20_000, "corporation escrow is excluded");
        let r = reconcile(&a, &b);
        assert_eq!(r.total(), 0);
        assert_eq!(r.part(Part::Cash), -20_000);
        assert_eq!(r.part(Part::Escrow), 20_000);
        assert_eq!(r.part(Part::Quantity), 0);

        // Orders are only attributed to the pilot whose market view loaded.
        let mut other = state(&[LYRA, ORION], Vec::new());
        orders(&mut other, ORION, Vec::new());
        let c = capture(&other, None, NOW).unwrap();
        assert!(c.owners.iter().all(|o| o.orders == Basis::NotObserved));
    }

    #[test]
    fn wealth_reconciliation_unselected_pilots_are_left_out() {
        let items = vec![item(LYRA, 1, TRIT, JITA, 10), item(ORION, 2, PYE, JITA, 10)];
        let mut s = state(&[LYRA, ORION], items);
        s.wealth.excluded.insert(ORION);
        let snap = capture(&s, Some(&quotes(&[(TRIT, 1.0), (PYE, 1.0)])), NOW).unwrap();
        assert_eq!(snap.owners.len(), 1);
        assert!(snap.lines.iter().all(|l| l.owner == LYRA));
        assert!(
            !snap.prices.contains_key(&PYE),
            "no mark reveals what was left out"
        );
        s.wealth.excluded.insert(LYRA);
        assert!(capture(&s, None, NOW).is_none());
        assert_eq!(quote_types(&s, NOW), Vec::<i64>::new());
    }

    #[test]
    fn wealth_reconciliation_expired_asset_status_is_out_of_date_not_loss() {
        let items = vec![item(LYRA, 1, TRIT, JITA, 10)];
        let marks = quotes(&[(TRIT, 10.0)]);
        let before = capture(&state(&[LYRA], items.clone()), Some(&marks), NOW).unwrap();
        assert_eq!(before.owners[0].holdings, Basis::Included);

        // The saved status still says complete, but it expired.
        let mut expired = state(&[LYRA], items.clone());
        let saved = expired
            .coverage
            .records
            .get_mut(&(LYRA, Source::Assets))
            .unwrap();
        saved.expires_at = Some(NOW - 1);
        assert_eq!(saved.status, Status::Complete);
        assert_eq!(quote_types(&expired, NOW), Vec::<i64>::new());
        let after = capture(&expired, Some(&marks), NOW).unwrap();
        assert_eq!(after.owners[0].holdings, Basis::Stale);
        assert!(after.lines.is_empty(), "expired holdings are never copied");
        let r = reconcile(&before, &after);
        assert_eq!(r.total(), -10_000);
        assert_eq!(r.part(Part::Coverage), r.total(), "not a loss");
        assert_eq!(r.part(Part::Quantity), 0);
        assert_eq!(r.changes[0].after, Some(Basis::Stale));

        // A refresh in flight does not make the old status current either.
        let mut pending = state(&[LYRA], items);
        pending.coverage.records.remove(&(LYRA, Source::Assets));
        let ticket = pending.coverage.begin(LYRA, Source::Assets, NOW, 1);
        assert!(ticket.is_some());
        pending
            .coverage
            .records
            .insert((LYRA, Source::Assets), record(LYRA, Status::Complete));
        let during = capture(&pending, None, NOW).unwrap();
        assert_eq!(during.owners[0].holdings, Basis::Stale);
    }

    fn sell(type_id: i64, units: i64, issued_at: Option<i64>) -> CharacterOrder {
        CharacterOrder {
            type_id,
            location_id: JITA,
            price: 11.0,
            volume_remain: units,
            issued: issued_at.map(rfc3339).unwrap_or_default(),
            ..Default::default()
        }
    }

    #[test]
    fn wealth_reconciliation_incompatible_held_and_listed_times_are_never_summed() {
        let marks = quotes(&[(TRIT, 10.0), (PYE, 5.0)]);
        // Assets were observed at NOW - 60 and still show 10 Tritanium.
        let held = || state(&[LYRA], vec![item(LYRA, 1, TRIT, JITA, 10)]);
        let mut cached = held();
        orders(&mut cached, LYRA, Vec::new());
        let before = capture(&cached, Some(&marks), NOW).unwrap();

        // The same 10 units were listed after that asset view.
        let mut newer = held();
        orders(&mut newer, LYRA, vec![sell(TRIT, 10, Some(NOW - 40))]);
        let after = capture(&newer, Some(&marks), NOW).unwrap();
        assert_eq!(after.owners[0].orders, Basis::Conflict);
        assert_eq!(after.lines, vec![line(LYRA, TRIT, 10)], "counted once");
        assert_eq!(net_worth(&after), 100_000 + 10_000, "never 20 units");
        let r = reconcile(&before, &after);
        assert_eq!(r.total(), 0);
        assert!(r.changes.iter().all(|c| c.bucket == Bucket::Orders));
        assert_eq!(r.part(Part::Quantity), 0);

        // An order list older than the asset view may still show a listing
        // that was cancelled back into the hangar.
        let mut older = held();
        orders(&mut older, LYRA, vec![sell(TRIT, 10, Some(NOW - 600))]);
        older.wealth.orders_seen = Some((LYRA, NOW - 90));
        assert_eq!(
            capture(&older, None, NOW).unwrap().owners[0].orders,
            Basis::Conflict
        );
        // A listing time that cannot be read cannot be trusted.
        let mut unknown = held();
        orders(&mut unknown, LYRA, vec![sell(TRIT, 10, None)]);
        assert_eq!(
            capture(&unknown, None, NOW).unwrap().owners[0].orders,
            Basis::Conflict
        );
        // An expired order list is out of date, whatever it holds.
        let mut stale = held();
        orders(&mut stale, LYRA, vec![sell(PYE, 4, Some(NOW - 600))]);
        stale.wealth.orders_seen = Some((LYRA, NOW - ORDERS_CURRENT - 1));
        let view = capture(&stale, None, NOW).unwrap();
        assert_eq!(view.owners[0].orders, Basis::Stale);
        assert_eq!(view.owners[0].escrow, 0);
        // Order times from another pilot's market view never apply.
        stale.wealth.orders_seen = Some((ORION, NOW - 30));
        assert_eq!(
            capture(&stale, None, NOW).unwrap().owners[0].orders,
            Basis::NotObserved
        );

        // Compatible views are summed: the listing predates the asset view,
        // and a newer listing of a type not held cannot overlap.
        let mut agreed = held();
        orders(
            &mut agreed,
            LYRA,
            vec![sell(TRIT, 5, Some(NOW - 600)), sell(PYE, 4, Some(NOW - 40))],
        );
        let both = capture(&agreed, Some(&marks), NOW).unwrap();
        assert_eq!(both.owners[0].orders, Basis::Included);
        let units: i64 = both.lines.iter().map(Line::units).sum();
        assert_eq!(units, 10 + 5 + 4);
    }

    #[test]
    fn wealth_reconciliation_listed_only_stock_is_quoted_through_live_selection() {
        // The whole stack is listed: nothing of it is left in the hangar.
        let mut listed = state(&[LYRA], Vec::new());
        orders(&mut listed, LYRA, vec![sell(TRIT, 10, Some(NOW - 600))]);
        assert_eq!(quote_types(&listed, NOW), vec![TRIT]);
        let snap = capture(&listed, Some(&live_marks(&listed, &[(TRIT, 10.0)])), NOW).unwrap();
        assert_eq!(snap.prices.get(&TRIT), Some(&10.0));
        assert_eq!(net_worth(&snap), 100_000 + 10_000);

        // Held and listed types are ranked together before the cap, so a
        // large listing outranks many small held stacks.
        let small: Vec<PantryItem> = (0..40)
            .map(|n| item(LYRA, 100 + n, 1_000 + n, JITA, 1))
            .collect();
        let mut crowded = state(&[LYRA], small);
        orders(&mut crowded, LYRA, vec![sell(TRIT, 500, Some(NOW - 600))]);
        let asked = quote_types(&crowded, NOW);
        assert_eq!(asked.len(), MAX_TYPES);
        assert_eq!(asked[0], TRIT);
    }

    #[test]
    fn wealth_reconciliation_unpriced_transfer_is_not_quoted_never_zero() {
        const ODD: i64 = 99;
        let a = snap(
            1,
            vec![owner(LYRA, 0), owner(ORION, 0)],
            vec![line(LYRA, ODD, 10), line(LYRA, TRIT, 4)],
            &[(TRIT, 10.0)],
        );
        let b = snap(
            2,
            vec![owner(LYRA, 0), owner(ORION, 0)],
            vec![line(ORION, ODD, 10), line(ORION, TRIT, 4)],
            &[(TRIT, 10.0)],
        );
        let r = reconcile(&a, &b);
        assert_eq!(r.total(), 0);
        assert!(Part::ALL.iter().all(|p| r.part(*p) == 0), "{r:?}");
        assert_eq!(r.moved_units, 14);
        assert_eq!(r.moved_unquoted, 10, "tracked apart from priced units");
        assert_eq!(r.moved_value, 4_000, "only the quoted units have value");
        let odd = r.types.iter().find(|t| t.type_id == ODD).unwrap();
        assert_eq!((odd.before_price, odd.after_price), (None, None));
        assert_eq!(odd.moved, 10);
    }

    fn pending(rt: &tokio::runtime::Runtime) -> (Quoting, tokio::sync::oneshot::Sender<Quotes>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = rt.spawn(std::future::pending::<()>());
        (Quoting { rx, task }, tx)
    }

    #[test]
    fn wealth_reconciliation_selection_changes_and_removal_cancel_late_marks() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut s = state(&[LYRA, ORION], Vec::new());
        for change in 0..3 {
            let (quoting, tx) = pending(&rt);
            s.wealth.quoting = Some(quoting);
            match change {
                0 => s.wealth.set_included(ORION, false),
                1 => s.set_active_character(ORION),
                _ => s.remove_character(LYRA),
            }
            assert!(!s.wealth.quoting(), "change {change}");
            assert!(
                tx.send(quotes(&[(TRIT, 1.0)])).is_err(),
                "a late answer has nowhere to land"
            );
        }
        // Re-selecting an already included pilot is not a change.
        let (quoting, _tx) = pending(&rt);
        s.wealth.quoting = Some(quoting);
        s.wealth.set_included(ORION, true);
        s.wealth.set_included(ORION, true);
        assert!(!s.wealth.quoting());
        let (quoting, _tx) = pending(&rt);
        s.wealth.quoting = Some(quoting);
        s.wealth.set_included(ORION, true);
        assert!(s.wealth.quoting(), "no change, no cancel");
    }

    #[test]
    fn wealth_reconciliation_forget_keeps_an_explicit_exclusion() {
        let mut s = state(&[LYRA, ORION], vec![item(ORION, 1, TRIT, JITA, 5)]);
        s.wealth
            .record(snap(1, vec![owner(LYRA, 1), owner(ORION, 2)], vec![], &[]));
        s.wealth.set_included(ORION, false);
        s.wealth.forget(ORION);
        assert!(s.wealth.excluded.contains(&ORION), "still left out");
        let next = capture(&s, None, NOW).unwrap();
        assert!(next.owners.iter().all(|o| o.character_id == LYRA));
        assert!(next.lines.is_empty());
        // Leaving the roster drops the choice with the pilot.
        s.remove_character(ORION);
        assert!(!s.wealth.excluded.contains(&ORION));
    }

    #[test]
    fn wealth_reconciliation_end_choices_never_hide_the_comparison() {
        let mut w = WealthState::default();
        for at in 1..=3 {
            w.record(snap(at, vec![owner(LYRA, at)], vec![], &[]));
        }
        let ids: Vec<i64> = w.history.iter().map(|s| s.id).collect();
        let ends: Vec<i64> = w.end_choices().iter().map(|s| s.id).collect();
        assert_eq!(ends, ids[1..], "the oldest view cannot end a pair");
        let starts: Vec<i64> = w.start_choices(ids[1]).iter().map(|s| s.id).collect();
        assert_eq!(starts, ids[..1]);
        // Even a stale choice of the oldest view keeps a valid pair.
        w.after = Some(ids[0]);
        w.before = Some(ids[2]);
        let (a, b) = w.pair().unwrap();
        assert_eq!((a.id, b.id), (ids[1], ids[2]));
        w.after = Some(ids[1]);
        let (a, b) = w.pair().unwrap();
        assert_eq!((a.id, b.id), (ids[0], ids[1]));
    }

    /// Small deterministic generator, so the property check needs no crate.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self, n: u64) -> i64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n) as i64
        }
        fn basis(&mut self) -> Basis {
            [
                Basis::Included,
                Basis::Included,
                Basis::Included,
                Basis::Denied,
                Basis::Partial,
                Basis::NotObserved,
                Basis::Stale,
                Basis::Conflict,
            ][self.next(8) as usize]
        }
    }

    fn random(rng: &mut Rng, taken_at: i64) -> Snapshot {
        let mut owners = Vec::new();
        let mut lines = Vec::new();
        for id in [LYRA, ORION, 90_000_003] {
            if rng.next(5) == 0 {
                continue;
            }
            let (cash, holdings, orders) = (rng.basis(), rng.basis(), rng.basis());
            owners.push(Owner {
                character_id: id,
                cash,
                holdings,
                orders,
                balance: if cash.included() {
                    rng.next(10_000_000)
                } else {
                    0
                },
                escrow: if orders.included() {
                    rng.next(100_000)
                } else {
                    0
                },
                observed_at: None,
                excluded_units: rng.next(3),
            });
            for kind in 1..=6 {
                for place in 1..=2 {
                    let held = if holdings.included() {
                        rng.next(4) * rng.next(1_000)
                    } else {
                        0
                    };
                    let listed = if orders.included() {
                        rng.next(3) * rng.next(50)
                    } else {
                        0
                    };
                    if held + listed > 0 {
                        lines.push(Line {
                            owner: id,
                            type_id: kind,
                            place,
                            held,
                            listed,
                        });
                    }
                }
            }
        }
        let mut prices = BTreeMap::new();
        for kind in 1..=6 {
            if rng.next(4) != 0 {
                prices.insert(kind, (rng.next(2_000_000) + 1) as f64 / 1_000.0);
            }
        }
        Snapshot {
            id: taken_at,
            taken_at,
            hub: "Jita".into(),
            priced_at: None,
            owners,
            lines,
            prices,
        }
    }

    #[test]
    fn wealth_reconciliation_components_sum_exactly_for_generated_views() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for round in 0..2_000 {
            let a = random(&mut rng, 1);
            let b = random(&mut rng, 2);
            let r = reconcile(&a, &b);
            assert_eq!(sum(&r), r.total(), "round {round}");
            assert_eq!(r.part(Part::Transfers), 0, "transfers are net-neutral");
            assert_eq!(r.before_total, net_worth(&a));
            assert_eq!(reconcile(&b, &a).total(), -r.total());
            let same = reconcile(&a, &a);
            assert!(
                Part::ALL.iter().all(|p| same.part(*p) == 0),
                "round {round}"
            );
            assert!(!same.degraded());
        }
    }

    #[test]
    fn wealth_reconciliation_offline_restore_matches_saved_view() {
        let conn = db::open_in_memory().unwrap();
        for id in [LYRA, ORION] {
            repositories::upsert_character(
                &conn,
                &repositories::CharacterRow {
                    character_id: id,
                    name: "Pilot".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let items = vec![item(LYRA, 1, TRIT, JITA, 10), item(ORION, 2, PYE, 77, 3)];
        let mut live = state(&[LYRA, ORION], items);
        orders(&mut live, LYRA, Vec::new());
        let a = capture(&live, Some(&quotes(&[(TRIT, 10.0)])), NOW).unwrap();
        let b = capture(&live, Some(&quotes(&[(TRIT, 12.5), (PYE, 3.33)])), NOW + 60).unwrap();
        let ids = [
            store::save(&conn, &a).unwrap(),
            store::save(&conn, &b).unwrap(),
        ];
        let expected = reconcile(&a, &b);

        // Restart without network: the saved history alone reproduces the view.
        let mut offline = AppState::new(false);
        offline.offline = true;
        offline.wealth.history = store::list(&conn).unwrap();
        assert_eq!(
            offline
                .wealth
                .history
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            ids
        );
        let (before, after) = offline.wealth.pair().unwrap();
        assert_eq!(before, &Snapshot { id: ids[0], ..a });
        assert_eq!(reconcile(before, after), expected);
        assert_eq!(expected.part(Part::Price), 2_500);
        assert_eq!(expected.part(Part::Unquoted), 999);
    }

    #[test]
    fn wealth_reconciliation_pilot_removal_and_mode_reset_purge_memory() {
        let mut s = state(&[LYRA, ORION], Vec::new());
        s.wealth.retained = 2;
        for at in 1..=3 {
            s.wealth.record(snap(
                at,
                vec![owner(LYRA, 1), owner(ORION, 2)],
                vec![line(LYRA, TRIT, 1), line(ORION, PYE, 1)],
                &[(TRIT, 1.0), (PYE, 1.0)],
            ));
        }
        assert_eq!(s.wealth.history.len(), 2, "retention bounds memory too");
        s.wealth.confirm = Some(Action::Forget(ORION));
        s.remove_character(ORION);
        assert!(s.wealth.confirm.is_none());
        for snapshot in &s.wealth.history {
            assert!(snapshot.owners.iter().all(|o| o.character_id == LYRA));
            assert!(snapshot.lines.iter().all(|l| l.owner == LYRA));
            assert!(!snapshot.prices.contains_key(&PYE));
        }
        s.remove_character(LYRA);
        assert!(s.wealth.history.is_empty());
        s.wealth.record(snap(9, vec![owner(LYRA, 1)], vec![], &[]));
        s.wealth.purging.insert(ORION);
        s.reset_for_mode_switch();
        assert!(s.wealth.history.is_empty() && !s.wealth.loaded);
        assert!(
            s.wealth.purging.contains(&ORION),
            "an uncommitted purge survives a mode switch"
        );
    }
}
