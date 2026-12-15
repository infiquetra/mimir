//! LP store cash-out (#701, absorbing #692): net ISK per loyalty point at a
//! chosen number of redemptions, against order books that can execute now
//! at one trade hub.
//!
//! `net = executable sale - ISK price - trade-in cost - sales tax`, divided
//! by the LP spent. The sale walks live buy orders at the hub for every unit
//! the redemptions hand out. Units the bids cannot take earn nothing, so a
//! thin book never passes for a liquid one. A trade-in item the pilot holds
//! at the hub is charged at what it would sell for now, after sales tax.
//! Anything else, held units the bids cannot take included, is charged at
//! what buying it costs. Nothing is ever charged at 0 ISK. An offer that
//! needs analysis kredits, a book that is missing, stale or partial, a
//! store copy past its expiry, or a trade-in the market cannot supply is
//! listed as not ranked, with why. Offers whose bids take every unit rank
//! ahead of offers whose bids take only part, whatever the rate.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use crate::app::basket::{Hub, HUBS};
use crate::esi::endpoints::LoyaltyStore;
use crate::esi::models::LoyaltyOffer;
use crate::industry_dag::make_vs_buy::basket::{Destination, Snapshot};
use crate::industry_dag::make_vs_buy::station_fill_cents;
use crate::trade_calculator::{sales_tax_cents, SaleFees, MAX_CENTS};

pub const MAX_REDEMPTIONS: i64 = 10_000;
pub const DEFAULT_REDEMPTIONS: i64 = 10;
/// Market types one depth quote may read, as for an Industry basket.
pub const MAX_QUOTE_TYPES: usize = crate::esi::endpoints::basket::MAX_TYPES;

/// Whether the buy orders at the hub can take every unit the redemptions
/// hand out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    Liquid,
    Thin { sold: i64, wanted: i64 },
}

/// What one required trade-in item costs at these redemptions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TradeIn {
    pub type_id: i64,
    pub units: i64,
    /// Held units the bids can take, and what they would net now.
    pub held: i64,
    pub held_cents: i64,
    /// Units charged at what buying them costs.
    pub bought: i64,
    pub bought_cents: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quote {
    pub redemptions: i64,
    pub units: i64,
    pub sold: i64,
    /// What the live bids pay for the units they can take.
    pub gross: i64,
    pub isk: i64,
    pub inputs: i64,
    /// Sales tax on the sale. An immediate sale pays no broker fee.
    pub tax: i64,
    pub net: i64,
    pub lp: i64,
    pub depth: Depth,
    pub trade_ins: Vec<TradeIn>,
}

impl Quote {
    /// Hundredths of ISK per LP, half to even.
    pub fn per_lp(&self) -> Option<i64> {
        if self.lp <= 0 {
            return None;
        }
        let (n, d) = (i128::from(self.net), i128::from(self.lp));
        let (q, r) = (n.div_euclid(d), n.rem_euclid(d));
        let q = match (2 * r).cmp(&d) {
            std::cmp::Ordering::Greater => q + 1,
            std::cmp::Ordering::Equal if q % 2 != 0 => q + 1,
            _ => q,
        };
        i64::try_from(q).ok()
    }

    /// Compare net per LP exactly, without rounding either side.
    fn rate_cmp(&self, other: &Self) -> std::cmp::Ordering {
        (i128::from(self.net) * i128::from(other.lp))
            .cmp(&(i128::from(other.net) * i128::from(self.lp)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Ranked(Quote),
    NotRanked(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub offer: LoyaltyOffer,
    pub verdict: Verdict,
}

pub struct Inputs<'a> {
    pub offers: &'a [LoyaltyOffer],
    pub snapshot: Option<&'a Snapshot>,
    pub destination: Destination,
    /// Units the pilot holds at the hub, when holdings are known.
    pub held: Option<&'a BTreeMap<i64, i64>>,
    pub fees: SaleFees,
    pub redemptions: i64,
    pub now: i64,
    /// When the store copy the offers came from stops being current.
    pub offers_expire_at: i64,
}

const TOO_LARGE: &str = "Too large to price";
pub const OFFERS_EXPIRED: &str = "Offers expired · refresh the store";

fn quote(offer: &LoyaltyOffer, i: &Inputs<'_>) -> Result<Quote, &'static str> {
    let r = i.redemptions;
    if !(1..=MAX_REDEMPTIONS).contains(&r) {
        return Err("Choose 1 to 10,000 redemptions");
    }
    if offer.ak_cost > 0 {
        return Err("Needs analysis kredits");
    }
    if offer.lp_cost <= 0 || offer.quantity <= 0 || offer.isk_cost < 0 {
        return Err("Not a valid offer");
    }
    let lp = offer.lp_cost.checked_mul(r).ok_or(TOO_LARGE)?;
    let units = offer.quantity.checked_mul(r).ok_or(TOO_LARGE)?;
    let isk = offer
        .isk_cost
        .checked_mul(100)
        .and_then(|c| c.checked_mul(r))
        .filter(|c| *c <= MAX_CENTS)
        .ok_or(TOO_LARGE)?;
    let snapshot = i.snapshot.ok_or("No market quote yet")?;
    let station = i.destination.station;
    let product = snapshot.book(i.destination, offer.type_id, i.now)?;
    let sale = station_fill_cents(&product.orders, station, offer.type_id, units, true, i.now)
        .ok_or(TOO_LARGE)?;
    if sale.filled == 0 {
        return Err("No buyers at this hub");
    }
    let tax = sales_tax_cents(sale.cents, i.fees.accounting_level);
    let mut trade_ins = Vec::new();
    let mut inputs: i128 = 0;
    // One need per item: a repeated item must not read the same depth or
    // the same held stock twice.
    let mut needs: Vec<(i64, i64)> = Vec::new();
    for item in &offer.required_items {
        let need = item.quantity.checked_mul(r).ok_or(TOO_LARGE)?;
        match needs.iter_mut().find(|(kind, _)| *kind == item.type_id) {
            Some((_, total)) => *total = total.checked_add(need).ok_or(TOO_LARGE)?,
            None => needs.push((item.type_id, need)),
        }
    }
    for (type_id, need) in needs {
        let orders = &snapshot
            .book(i.destination, type_id, i.now)
            .map_err(|_| "Trade-in item not quoted")?
            .orders;
        let held = i
            .held
            .and_then(|h| h.get(&type_id))
            .copied()
            .unwrap_or(0)
            .clamp(0, need);
        // What the held units would fetch now, after sales tax.
        let sold =
            station_fill_cents(orders, station, type_id, held, true, i.now).ok_or(TOO_LARGE)?;
        let held_cents = sold.cents - sales_tax_cents(sold.cents, i.fees.accounting_level);
        // Everything else at what buying it costs.
        let to_buy = need - sold.filled;
        let bought =
            station_fill_cents(orders, station, type_id, to_buy, false, i.now).ok_or(TOO_LARGE)?;
        if bought.filled < to_buy {
            return Err(if held > 0 {
                "Held trade-in items have no price here"
            } else {
                "Not enough trade-in items for sale"
            });
        }
        inputs += i128::from(held_cents) + i128::from(bought.cents);
        trade_ins.push(TradeIn {
            type_id,
            units: need,
            held: sold.filled,
            held_cents,
            bought: to_buy,
            bought_cents: bought.cents,
        });
    }
    let inputs = i64::try_from(inputs)
        .ok()
        .filter(|c| *c <= MAX_CENTS)
        .ok_or(TOO_LARGE)?;
    let net = i128::from(sale.cents) - i128::from(isk) - i128::from(inputs) - i128::from(tax);
    let net = i64::try_from(net)
        .ok()
        .filter(|n| n.abs() <= MAX_CENTS)
        .ok_or(TOO_LARGE)?;
    Ok(Quote {
        redemptions: r,
        units,
        sold: sale.filled,
        gross: sale.cents,
        isk,
        inputs,
        tax,
        net,
        lp,
        depth: if sale.complete() {
            Depth::Liquid
        } else {
            Depth::Thin {
                sold: sale.filled,
                wanted: units,
            }
        },
        trade_ins,
    })
}

/// Rank offers whose bids take every unit first, then offers whose bids
/// take only part; within each, by exact net ISK per LP at the chosen
/// redemptions, best first, then the lower offer id. Offers that cannot be
/// priced, every offer of an expired store copy included, follow in their
/// store order with their reason.
pub fn rank(inputs: &Inputs<'_>) -> Vec<Row> {
    let mut ranked = Vec::new();
    let mut not = Vec::new();
    let expired = inputs.now >= inputs.offers_expire_at;
    for offer in inputs.offers {
        let quoted = if expired {
            Err(OFFERS_EXPIRED)
        } else {
            quote(offer, inputs)
        };
        match quoted {
            Ok(q) => ranked.push(Row {
                offer: offer.clone(),
                verdict: Verdict::Ranked(q),
            }),
            Err(why) => not.push(Row {
                offer: offer.clone(),
                verdict: Verdict::NotRanked(why),
            }),
        }
    }
    ranked.sort_by(|a, b| match (&a.verdict, &b.verdict) {
        (Verdict::Ranked(x), Verdict::Ranked(y)) => matches!(y.depth, Depth::Liquid)
            .cmp(&matches!(x.depth, Depth::Liquid))
            .then_with(|| y.rate_cmp(x))
            .then(a.offer.offer_id.cmp(&b.offer.offer_id)),
        _ => std::cmp::Ordering::Equal,
    });
    tracing::debug!(
        ranked = ranked.len(),
        not_ranked = not.len(),
        "[WALLET] LP offers ranked"
    );
    ranked.extend(not);
    ranked
}

/// Every market type a depth quote of these offers must read: products and
/// trade-in items.
pub fn quote_types<'a>(offers: impl IntoIterator<Item = &'a LoyaltyOffer>) -> BTreeSet<i64> {
    let mut types = BTreeSet::new();
    for offer in offers {
        types.insert(offer.type_id);
        types.extend(offer.required_items.iter().map(|i| i.type_id));
    }
    types
}

/// Free units of these items the pilot holds at the station: a pantry
/// observation of that pilot under a day old, less what station readiness
/// reservations claim and the pilot's protected floor there, as the
/// Industry basket counts stock. `Err` says why holdings cannot be
/// established: then every trade-in is charged at what buying it costs.
pub fn held_at(
    pantry: &crate::pantry::PantrySnapshot,
    reservations: Option<&[crate::pantry::readiness::Reservation]>,
    pilot: i64,
    station: i64,
    kinds: &BTreeSet<i64>,
    now: i64,
) -> Result<BTreeMap<i64, i64>, &'static str> {
    const UNREAD: &str = "Hangar not read for this pilot";
    let observed = *pantry.observed.get(&pilot).ok_or(UNREAD)?;
    if pantry.step_up_character_ids.contains(&pilot) {
        return Err("Hangar needs this pilot to sign in again");
    }
    if !(0..86_400).contains(&now.saturating_sub(observed)) {
        return Err("Hangar read over a day ago");
    }
    let reservations = reservations.ok_or("Station reservations not loaded")?;
    let mut held = BTreeMap::new();
    for &kind in kinds {
        if pantry.station_stock.uncertain.contains(&(pilot, kind)) {
            return Err("Hangar stock uncertain for a trade-in item");
        }
        let key = crate::pantry::indexer::StockKey {
            kind,
            owner: pilot,
            station,
        };
        let units = pantry.station_stock.units.get(&key).copied().unwrap_or(0);
        let mut reserved = 0i64;
        let mut floor = 0;
        for row in reservations {
            reserved = reserved
                .checked_add(row.claims.get(&key).copied().unwrap_or(0))
                .ok_or(TOO_LARGE)?;
            if row.plan.pilot == pilot && row.plan.destination == station {
                floor = floor.max(*row.plan.protected.get(&kind).unwrap_or(&0));
            }
        }
        let free = units
            .checked_sub(floor)
            .map(|u| u.max(0))
            .and_then(|u| u.checked_sub(reserved))
            .ok_or(TOO_LARGE)?;
        if free < 0 {
            return Err("Reservations claim more than the hangar holds");
        }
        if free > 0 {
            held.insert(kind, free);
        }
    }
    Ok(held)
}

/// Trade-in stock read for one pilot, hub and set of items. It is used only
/// while all three still match what is chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldStock {
    pub pilot: i64,
    pub station: i64,
    pub kinds: BTreeSet<i64>,
    /// Free units by item, or why none are counted.
    pub units: Result<BTreeMap<i64, i64>, &'static str>,
}

/// Where the shown offers came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Read from ESI this session, or a stored copy still inside its day.
    Current {
        fetched_at: i64,
    },
    /// A stored copy from before ESI's last daily renewal.
    OutOfDate {
        fetched_at: i64,
    },
    Demo,
}

/// A background request whose result lands in its own slot. Dropping the
/// job aborts the task, so a late result has nowhere to land.
#[derive(Debug)]
pub struct Job<T> {
    pub slot: Arc<Mutex<Option<T>>>,
    pub(crate) task: Option<tokio::task::JoinHandle<()>>,
}

impl<T> Job<T> {
    pub fn new(slot: Arc<Mutex<Option<T>>>, task: Option<tokio::task::JoinHandle<()>>) -> Self {
        Self { slot, task }
    }

    /// The result, once it has landed.
    pub fn take(&self) -> Option<T> {
        self.slot.lock().ok().and_then(|mut s| s.take())
    }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// What a store request returned.
pub type StoreResult = Result<LoyaltyStore, &'static str>;

#[derive(Debug)]
pub struct LpState {
    pub corporation: Option<i64>,
    pub store: Option<Arc<LoyaltyStore>>,
    pub origin: Option<Origin>,
    pub chosen: BTreeSet<i64>,
    pub redemptions: String,
    pub search: String,
    pub hub: Hub,
    pub snapshot: Option<Arc<Snapshot>>,
    /// Trade-in units the pilot holds at the hub, when the pantry vouches
    /// for them. Refreshed by the shell every frame offers are chosen.
    pub held: Option<HeldStock>,
    pub notice: Option<&'static str>,
    pub(crate) store_job: Option<Job<StoreResult>>,
    pub(crate) quote_job: Option<Job<Snapshot>>,
}

impl Default for LpState {
    fn default() -> Self {
        Self {
            corporation: None,
            store: None,
            origin: None,
            chosen: BTreeSet::new(),
            redemptions: DEFAULT_REDEMPTIONS.to_string(),
            search: String::new(),
            hub: HUBS[0],
            snapshot: None,
            held: None,
            notice: None,
            store_job: None,
            quote_job: None,
        }
    }
}

impl LpState {
    pub fn loading(&self) -> bool {
        self.store_job.is_some() || self.quote_job.is_some()
    }

    pub fn redemptions(&self) -> Option<i64> {
        self.redemptions
            .trim()
            .replace(',', "")
            .parse::<i64>()
            .ok()
            .filter(|r| (1..=MAX_REDEMPTIONS).contains(r))
    }

    /// Every trade-in item of the chosen offers.
    pub fn trade_in_kinds(&self) -> BTreeSet<i64> {
        self.chosen_offers()
            .iter()
            .flat_map(|o| o.required_items.iter().map(|i| i.type_id))
            .collect()
    }

    /// The held stock read for this pilot, the chosen hub and the chosen
    /// offers' trade-ins, or why there is none.
    pub fn held_for(&self, pilot: Option<i64>) -> Result<&BTreeMap<i64, i64>, &'static str> {
        match &self.held {
            Some(h)
                if Some(h.pilot) == pilot
                    && h.station == self.hub.destination.station
                    && h.kinds == self.trade_in_kinds() =>
            {
                h.units.as_ref().map_err(|why| *why)
            }
            _ => Err("Hangar not read for this hub yet"),
        }
    }

    pub fn chosen_offers(&self) -> Vec<LoyaltyOffer> {
        self.store
            .as_ref()
            .map(|s| {
                s.offers
                    .iter()
                    .filter(|o| self.chosen.contains(&o.offer_id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Choose or drop an offer. Choosing is refused once the quote would
    /// need more market types than one request may read.
    pub fn toggle(&mut self, offer: &LoyaltyOffer) -> bool {
        self.held = None;
        if self.chosen.remove(&offer.offer_id) {
            return true;
        }
        let mut offers = self.chosen_offers();
        offers.push(offer.clone());
        if quote_types(&offers).len() > MAX_QUOTE_TYPES {
            self.notice = Some("A depth quote reads at most 32 market types");
            return false;
        }
        self.chosen.insert(offer.offer_id);
        true
    }

    /// Another store or hub: nothing from the old one carries over, and an
    /// unfinished request is dropped.
    pub fn select_store(&mut self, corporation: i64) {
        if self.corporation == Some(corporation) {
            return;
        }
        *self = Self {
            corporation: Some(corporation),
            hub: self.hub,
            redemptions: std::mem::take(&mut self.redemptions),
            ..Self::default()
        };
    }

    pub fn select_hub(&mut self, hub: Hub) {
        if self.hub != hub {
            self.hub = hub;
            self.snapshot = None;
            self.quote_job = None;
            self.held = None;
        }
    }

    pub fn reset_pilot(&mut self) {
        *self = Self {
            hub: self.hub,
            ..Self::default()
        };
    }
}

/// What sales tax the ranking assumes, and on what basis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeeBasis {
    /// Levels typed into the Industry basket's fee override.
    SetByHand,
    /// This pilot's current skills (or the demo pilot's).
    Skills,
    /// Skills not current: Accounting 0, the highest sales tax there is.
    WorstCase,
}

impl FeeBasis {
    pub fn label(self) -> &'static str {
        match self {
            Self::SetByHand => "Sales tax at the fee levels set by hand in the Industry basket",
            Self::Skills => "Sales tax at this pilot's current Accounting skill",
            Self::WorstCase => "Skills not current · sales tax at Accounting 0, the most it can be",
        }
    }
}

impl crate::app::state::AppState {
    /// Fees for an LP cash-out ranking. Skill levels count only while the
    /// pilot's skills are current; otherwise the worst case, labelled.
    pub fn lp_fees(&self) -> (SaleFees, FeeBasis) {
        use crate::storage::coverage::Source;
        if self.basket.override_skills {
            return (self.basket.fees, FeeBasis::SetByHand);
        }
        let current = self
            .active_character_id
            .is_some_and(|id| self.demo || self.source_current(id, Source::Skills));
        if current {
            (self.basket_fees(), FeeBasis::Skills)
        } else {
            (SaleFees::default(), FeeBasis::WorstCase)
        }
    }

    /// Free trade-in stock at the chosen hub for the chosen offers, only
    /// while the pilot's assets are current.
    pub fn lp_held(&self) -> Option<HeldStock> {
        use crate::storage::coverage::Source;
        let pilot = self.active_character_id?;
        let lp = &self.activity.lp;
        let kinds = lp.trade_in_kinds();
        if kinds.is_empty() {
            return None;
        }
        let station = lp.hub.destination.station;
        let units = if !self.demo && !self.source_current(pilot, Source::Assets) {
            Err("Assets not current for this pilot")
        } else if let Some(pantry) = self.pantry.as_ready() {
            held_at(
                pantry,
                self.station_ledger.as_deref(),
                pilot,
                station,
                &kinds,
                self.now_utc().timestamp(),
            )
        } else {
            Err("Hangar not read for this pilot")
        };
        Some(HeldStock {
            pilot,
            station,
            kinds,
            units,
        })
    }
}
