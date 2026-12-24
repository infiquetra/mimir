//! Make-vs-Buy market valuation for the Sankey-DAG (#643).
//!
//! Pure functions over order slices and a
//! [`crate::production_chain::BuildPlan`] — no egui, no state, no
//! network. Logs nothing: like `crate::reaction_calculator` this
//! runs at render cadence, and the canvas logs the user actions
//! (Build/Buy toggles) that change its inputs. The grounding
//! rules:
//!
//! - Buying a batch walks the sell-side book best-price-first
//!   (slippage-aware VWAP). A book that cannot fill the full
//!   batch is `Market Quote Needed` — the last price is never
//!   extrapolated and a missing price is never `0 ISK`.
//! - Selling the product walks the buy-side book the same way:
//!   an INSTANT sell into existing buy orders. Instant sells pay
//!   sales tax only — the broker fee is charged when PLACING an
//!   order, so it never comes off this gross (#643 repair P2-2;
//!   the summary labels the sale mode so the number is never
//!   mistaken for a listed-order price).
//! - Sales tax is the *Revenant* 7.5% base reduced 11% per
//!   Accounting level (0..5): `0.075 * (1 - 0.11 * level)`.
//! - Manufacturing material efficiency uses the EVE rule
//!   `max(runs, ceil(round2(per_run * runs * (1 - ME) * (1 - rig))))`
//!   — EVE rounds the scaled quantity to 2 decimals BEFORE the
//!   ceiling (#643 repair P3-1);
//!   reactions go through
//!   [`crate::reaction_calculator::calculate_inputs`], which
//!   validates the recipe and applies this same rule.
//! - Job fees follow CCP's published formula (see
//!   [`JobFeeRates`]): `EIV * (SCI * structure bonus + facility
//!   tax + SCC surcharge)`. The EIV counts the materials of an
//!   unresearched blueprint, so material efficiency never lowers
//!   the fee. No adjusted-price feed exists in the app yet, so
//!   those materials are valued at quoted asks, labelled an
//!   estimate wherever it renders, and fees are `None` whenever
//!   SCI or any job material quote is unavailable.

use std::collections::{BTreeMap, HashSet};

use crate::esi::models::{CharacterBlueprint, RegionalOrder};
use crate::names::industry_ref::{IndustryRef, MANUFACTURING_ACTIVITY_ID, REACTION_ACTIVITY_ID};
use crate::production_chain::{BuildPlan, ChainNode, ChainNodeKind};

/// Badge for any node or total whose market price is not loaded
/// or cannot fill the batch. Never rendered as a number.
pub const MARKET_QUOTE_NEEDED_LABEL: &str = "Market Quote Needed";

pub mod basket;
pub use crate::trade_calculator::{
    sales_tax_rate, ACCOUNTING_TAX_REDUCTION_PER_LEVEL, BASE_SALES_TAX_RATE,
};

const MAX_EXACT_FLOAT_QUANTITY: i64 = 9_007_199_254_740_992;

/// Secure Commerce Commission surcharge on manufacturing and reaction
/// jobs: 4% of the estimated item value, wherever the job runs. (Blueprint
/// research pays half; this module never prices research.)
/// <https://www.eveonline.com/news/view/patch-notes-version-21-06>
pub const SCC_JOB_SURCHARGE_RATE: f64 = 0.04;

/// Facility tax at every NPC station: 0.25% of the estimated item value.
/// <https://www.eveonline.com/news/view/viridian-expansion-notes>
pub const NPC_FACILITY_TAX_RATE: f64 = 0.0025;

/// The rates that make up a job installation fee, as fractions. CCP's
/// formula is `EIV * ((SCI * bonuses) + FacilityTax + SCC + AlphaClone)`:
/// both taxes apply to the item value itself, not to the index fee, and
/// a structure's bonus reduces only the index part.
/// <https://www.eveonline.com/news/view/viridian-expansion-notes>
///
/// The 0.25% alpha clone tax is left out: ESI does not say which pilots
/// are alphas. Wherever fees render, the text says so.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JobFeeRates {
    pub system_index: f64,
    /// Reduction of the index fee: 0.03 at a Raitaru, 0.04 at an Azbel,
    /// 0.05 at a Sotiyo (`strEngCostBonus`), 0 at an NPC station.
    pub structure_cost_bonus: f64,
    pub facility_tax: f64,
    pub scc_surcharge: f64,
}

impl JobFeeRates {
    /// A job at an NPC station: no bonus, 0.25% tax and the surcharge.
    pub fn npc_station(system_index: f64) -> Self {
        Self {
            system_index,
            structure_cost_bonus: 0.0,
            facility_tax: NPC_FACILITY_TAX_RATE,
            scc_surcharge: SCC_JOB_SURCHARGE_RATE,
        }
    }

    /// The whole fee as a fraction of the estimated item value, or `None`
    /// when any part is outside 0 to 1.
    pub fn combined(self) -> Option<f64> {
        let valid = [
            self.system_index,
            self.structure_cost_bonus,
            self.facility_tax,
            self.scc_surcharge,
        ]
        .iter()
        .all(|rate| (0.0..=1.0).contains(rate));
        let index_fee = self.system_index * (1.0 - self.structure_cost_bonus);
        valid.then_some(index_fee + self.facility_tax + self.scc_surcharge)
    }

    /// The installation fee for one job, or `None` for a negative or
    /// non-finite item value or an invalid rate.
    pub fn fee(self, estimated_item_value_isk: f64) -> Option<f64> {
        if !estimated_item_value_isk.is_finite() || estimated_item_value_isk < 0.0 {
            return None;
        }
        let fee = estimated_item_value_isk * self.combined()?;
        fee.is_finite().then_some(fee)
    }
}

/// One order-book level in best-first walking order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BookLevel {
    pub price: f64,
    pub volume: i64,
}

/// Both sides of every loaded type's book, best price first
/// (asks ascending, bids descending). Built from whatever public
/// orders the app has actually loaded — types without loaded
/// orders are simply absent, which downstream reads as
/// `Market Quote Needed`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OrderBooks {
    pub asks: BTreeMap<i64, Vec<BookLevel>>,
    pub bids: BTreeMap<i64, Vec<BookLevel>>,
}

/// Cheap content fingerprint of a loaded order set (#643 repair
/// P2-3): hosts key their per-frame `OrderBooks` memo on it so
/// the sort in [`OrderBooks::from_orders`] runs per market
/// snapshot, not per frame. Order-sensitive fold over the fields
/// the book walk reads; collisions only risk one stale frame of
/// quotes, never a wrong quantity.
pub fn orders_fingerprint(orders: &[RegionalOrder]) -> u64 {
    fn mix(state: u64, value: u64) -> u64 {
        (state.rotate_left(5) ^ value).wrapping_mul(0x517C_C1B7_2722_0A95)
    }
    let mut state = mix(0x4F52_4445_5253_0001, orders.len() as u64);
    for order in orders {
        state = mix(state, order.type_id as u64);
        state = mix(state, order.volume_remain as u64);
        state = mix(state, order.price.to_bits());
        state = mix(state, u64::from(order.is_buy_order));
    }
    state
}

impl OrderBooks {
    pub fn from_orders(orders: &[RegionalOrder]) -> Self {
        let mut books = Self::default();
        for order in orders {
            if order.type_id <= 0
                || order.volume_remain <= 0
                || !order.price.is_finite()
                || order.price <= 0.0
            {
                continue;
            }
            let level = BookLevel {
                price: order.price,
                volume: order.volume_remain,
            };
            if order.is_buy_order {
                books.bids.entry(order.type_id).or_default().push(level);
            } else {
                books.asks.entry(order.type_id).or_default().push(level);
            }
        }
        for levels in books.asks.values_mut() {
            levels.sort_by(|a, b| a.price.total_cmp(&b.price));
        }
        for levels in books.bids.values_mut() {
            levels.sort_by(|a, b| b.price.total_cmp(&a.price));
        }
        books
    }

    pub fn asks_for(&self, type_id: i64) -> &[BookLevel] {
        self.asks.get(&type_id).map_or(&[], Vec::as_slice)
    }

    pub fn bids_for(&self, type_id: i64) -> &[BookLevel] {
        self.bids.get(&type_id).map_or(&[], Vec::as_slice)
    }
}

/// Result of walking a book for a wanted volume. `complete` is
/// false on partial-depth exhaustion: `total_cost` then covers
/// only the filled part and must not be presented as the batch
/// cost.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VwapFill {
    pub wanted: i64,
    pub filled: i64,
    pub total_cost: f64,
    pub vwap: Option<f64>,
    pub levels_consumed: usize,
    pub complete: bool,
}

/// Walk best-first levels for `volume` units. Invalid levels
/// (non-positive/non-finite price, non-positive volume) are
/// skipped, never priced as zero.
pub fn walk_book(levels: &[BookLevel], volume: i64) -> VwapFill {
    if volume <= 0 {
        return VwapFill {
            wanted: volume.max(0),
            filled: 0,
            total_cost: 0.0,
            vwap: None,
            levels_consumed: 0,
            complete: true,
        };
    }
    let mut remaining = volume;
    let mut filled: i64 = 0;
    let mut total_cost = 0.0f64;
    let mut levels_consumed = 0usize;
    for level in levels {
        if remaining == 0 {
            break;
        }
        if level.volume <= 0 || !level.price.is_finite() || level.price <= 0.0 {
            continue;
        }
        let take = level.volume.min(remaining);
        filled += take;
        remaining -= take;
        total_cost += level.price * take as f64;
        levels_consumed += 1;
    }
    VwapFill {
        wanted: volume,
        filled,
        total_cost,
        vwap: (filled > 0).then_some(total_cost / filled as f64),
        levels_consumed,
        complete: remaining == 0,
    }
}

/// Executable depth at a single station. Selling consumes bids, buying
/// consumes asks. Check minimum lots against the *remaining* quantity.
pub fn station_fill(
    orders: &[RegionalOrder],
    station: i64,
    type_id: i64,
    quantity: i64,
    selling: bool,
) -> VwapFill {
    let mut matching: Vec<_> = orders
        .iter()
        .filter(|o| {
            station > 0
                && type_id > 0
                && o.location_id == station
                && o.type_id == type_id
                && o.is_buy_order == selling
                && o.volume_remain > 0
                && o.min_volume >= 0
                && o.price.is_finite()
                && o.price > 0.0
        })
        .collect();
    matching.sort_by(|a, b| {
        let price = a.price.total_cmp(&b.price);
        (if selling { price.reverse() } else { price })
            .then_with(|| a.issued.cmp(&b.issued))
            .then(a.order_id.cmp(&b.order_id))
    });
    let mut remaining = quantity.max(0);
    let mut levels = Vec::<BookLevel>::new();
    for order in matching {
        if remaining == 0 {
            break;
        }
        let volume = remaining.min(order.volume_remain);
        if volume < order.min_volume.min(order.volume_remain) {
            continue;
        }
        if let Some(level) = levels.last_mut().filter(|level| level.price == order.price) {
            level.volume += volume;
        } else {
            levels.push(BookLevel {
                price: order.price,
                volume,
            });
        }
        remaining -= volume;
    }
    let fill = walk_book(&levels, quantity);
    if fill.total_cost.is_finite() {
        fill
    } else {
        walk_book(&[], quantity)
    }
}

/// How far ahead of the quote time an order's issue date may be before it
/// is refused: room for the market server's clock running a little ahead,
/// never minutes.
pub const ORDER_CLOCK_SKEW_SECS: i64 = 30;

/// True while an order is on the market at `now` by its own issue date and
/// duration: issued no later than `now` (within [`ORDER_CLOCK_SKEW_SECS`])
/// and expiring after it. An order whose issue date cannot be read is not
/// counted.
pub fn order_live(order: &RegionalOrder, now: i64) -> bool {
    chrono::DateTime::parse_from_rfc3339(order.issued.trim())
        .ok()
        .map(|issued| issued.timestamp())
        .filter(|issued| *issued <= now.saturating_add(ORDER_CLOCK_SKEW_SECS))
        .map(|issued| issued.saturating_add(order.duration.clamp(0, 365).saturating_mul(86_400)))
        .is_some_and(|expires| expires > now)
}

/// Units and hundredths of ISK an immediate trade can execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CentsFill {
    pub wanted: i64,
    pub filled: i64,
    pub cents: i64,
}

impl CentsFill {
    pub fn complete(&self) -> bool {
        self.wanted > 0 && self.filled == self.wanted
    }
}

/// The integer twin of [`station_fill`] over live orders only: selling
/// consumes bids, buying consumes asks, best price first, and an order
/// whose minimum lot is larger than what is left is skipped. Each order
/// is priced in whole cents. `None` when an amount leaves the cents range.
pub fn station_fill_cents(
    orders: &[RegionalOrder],
    station: i64,
    type_id: i64,
    quantity: i64,
    selling: bool,
    now: i64,
) -> Option<CentsFill> {
    let mut matching: Vec<(i64, &RegionalOrder)> = orders
        .iter()
        .filter(|o| {
            station > 0
                && type_id > 0
                && o.location_id == station
                && o.type_id == type_id
                && o.is_buy_order == selling
                && o.volume_remain > 0
                && o.min_volume >= 0
                && order_live(o, now)
        })
        .filter_map(|o| {
            crate::trade_calculator::isk_cents(o.price)
                .filter(|c| *c > 0)
                .map(|c| (c, o))
        })
        .collect();
    matching.sort_by(|(a, x), (b, y)| {
        let price = a.cmp(b);
        (if selling { price.reverse() } else { price })
            .then_with(|| x.issued.cmp(&y.issued))
            .then(x.order_id.cmp(&y.order_id))
    });
    let wanted = quantity.max(0);
    let mut remaining = wanted;
    let mut cents: i128 = 0;
    for (price, order) in matching {
        if remaining == 0 {
            break;
        }
        let take = remaining.min(order.volume_remain);
        if take < order.min_volume.min(order.volume_remain) {
            continue;
        }
        cents += i128::from(price) * i128::from(take);
        remaining -= take;
    }
    let cents = i64::try_from(cents)
        .ok()
        .filter(|c| *c <= crate::trade_calculator::MAX_CENTS)?;
    Some(CentsFill {
        wanted,
        filled: wanted - remaining,
        cents,
    })
}

/// A batch quote: either a complete fill or an honest badge.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BatchQuote {
    Quoted(VwapFill),
    QuoteNeeded { wanted: i64, filled: i64 },
}

impl BatchQuote {
    pub fn total_cost(&self) -> Option<f64> {
        match self {
            BatchQuote::Quoted(fill) => Some(fill.total_cost),
            BatchQuote::QuoteNeeded { .. } => None,
        }
    }

    pub fn unit_vwap(&self) -> Option<f64> {
        match self {
            BatchQuote::Quoted(fill) => fill.vwap,
            BatchQuote::QuoteNeeded { .. } => None,
        }
    }

    pub fn is_quote_needed(&self) -> bool {
        matches!(self, BatchQuote::QuoteNeeded { .. })
    }
}

/// Quote buying `volume` units from best-first asks.
pub fn quote_batch(levels: &[BookLevel], volume: i64) -> BatchQuote {
    let fill = walk_book(levels, volume);
    if fill.complete {
        BatchQuote::Quoted(fill)
    } else {
        BatchQuote::QuoteNeeded {
            wanted: fill.wanted,
            filled: fill.filled,
        }
    }
}

/// Blueprint + structure efficiency for one job. `me_percent`
/// and `te_percent` are the ESI percent values (ME 0..10, TE
/// 0..20); rig bonuses are fractions (0.024 = 2.4%).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EfficiencyProfile {
    pub me_percent: i64,
    pub te_percent: i64,
    pub rig_material_bonus: f64,
    pub rig_time_bonus: f64,
}

impl EfficiencyProfile {
    /// From an owned blueprint's researched efficiencies (the
    /// existing domain type) plus caller-supplied rig bonuses.
    pub fn from_blueprint(
        blueprint: &CharacterBlueprint,
        rig_material_bonus: f64,
        rig_time_bonus: f64,
    ) -> Self {
        Self {
            me_percent: blueprint.material_efficiency.clamp(0, 10),
            te_percent: blueprint.time_efficiency.clamp(0, 20),
            rig_material_bonus,
            rig_time_bonus,
        }
    }
}

fn valid_bonus(bonus: f64) -> bool {
    bonus.is_finite() && (0.0..1.0).contains(&bonus)
}

/// EVE manufacturing material quantity for `runs` runs of a
/// blueprint needing `base_per_run` of one material:
/// `max(runs, ceil(round2(base * runs * (1 - ME%) * (1 - rig))))`
/// — the floor is one unit per run, and EVE rounds the scaled
/// quantity to 2 decimal places BEFORE the ceiling, so a rig
/// product like 114.002 ceils to 114, not 115 (#643 repair
/// P3-1). `None` on invalid input or overflow past the
/// exact-integer f64 range.
pub fn adjusted_material_qty(
    base_per_run: i64,
    runs: i64,
    profile: EfficiencyProfile,
) -> Option<i64> {
    if base_per_run < 1 || runs < 1 || !(0..=10).contains(&profile.me_percent) {
        return None;
    }
    if !valid_bonus(profile.rig_material_bonus) {
        return None;
    }
    let total_base = base_per_run.checked_mul(runs)?;
    if total_base > MAX_EXACT_FLOAT_QUANTITY {
        return None;
    }
    // Exact decimal arithmetic, no float in the rounding path:
    // ME is an integer percent and rig bonuses are exact
    // decimals, read here at parts-per-million precision (every
    // facility/rig value in the game and this repo is exact
    // there). A float product mis-rounds exact ties — 2855 at
    // ME 5 / rig 2% is exactly 2658.005, which EVE rounds to
    // 2658.01 -> 2659, while f64 lands a hair below the tie and
    // yields 2658 (pinned by the brute-force test).
    // scaled*100 = total * (100-me)/100 * (1e6-rig_ppm)/1e6 * 100
    //             = total * (100-me) * (1e6-rig_ppm) / 1e6.
    let rig_ppm = (profile.rig_material_bonus * 1_000_000.0).round() as i128;
    let numerator =
        i128::from(total_base) * i128::from(100 - profile.me_percent) * (1_000_000 - rig_ppm);
    if numerator < 0 {
        return None;
    }
    // Round half up at the 2-decimal step, then ceil.
    let rounded100 = (2 * numerator + 1_000_000) / 2_000_000;
    let ceiled = (rounded100 + 99) / 100;
    if ceiled > i128::from(MAX_EXACT_FLOAT_QUANTITY) {
        return None;
    }
    Some((ceiled as i64).max(runs))
}

/// Adjusted direct materials for one job. Both activities use
/// [`adjusted_material_qty`] per material; reactions go through the
/// reaction calculator, which applies the facility bonus only
/// (reactions have no ME). Any other activity
/// or invalid input is `None`.
pub fn adjusted_job_materials(
    activity_id: i64,
    materials_per_run: &[(i64, i64)],
    runs: i64,
    profile: EfficiencyProfile,
) -> Option<Vec<(i64, i64)>> {
    match activity_id {
        REACTION_ACTIVITY_ID => crate::reaction_calculator::calculate_inputs(
            materials_per_run,
            runs,
            profile.rig_material_bonus,
        ),
        MANUFACTURING_ACTIVITY_ID => {
            let mut out = Vec::with_capacity(materials_per_run.len());
            for &(type_id, per_run) in materials_per_run {
                if type_id <= 0 {
                    return None;
                }
                out.push((type_id, adjusted_material_qty(per_run, runs, profile)?));
            }
            Some(out)
        }
        _ => None,
    }
}

/// Job duration in seconds: `base * runs * (1 - TE%) * (1 - rig)`.
pub fn job_seconds(
    base_seconds_per_run: f64,
    runs: i64,
    profile: EfficiencyProfile,
) -> Option<f64> {
    if runs < 1
        || !(0..=20).contains(&profile.te_percent)
        || !valid_bonus(profile.rig_time_bonus)
        || !base_seconds_per_run.is_finite()
        || base_seconds_per_run <= 0.0
    {
        return None;
    }
    let seconds = base_seconds_per_run
        * runs as f64
        * (1.0 - profile.te_percent as f64 / 100.0)
        * (1.0 - profile.rig_time_bonus);
    seconds.is_finite().then_some(seconds)
}

/// Total slot-hours for a plan when the caller can supply a
/// per-run base time for every job; `None` as soon as one job
/// lacks time data (never a partial sum dressed as the total).
/// The lookup is keyed by (blueprint type, production activity)
/// because the bundled catalogue carries one time per activity
/// and blueprints carry several activities — only the job's own
/// production activity is its build time (#643 repair P2-1:
/// `IndustryRef::activity_time_secs` now exposes them).
pub fn plan_slot_hours(
    plan: &BuildPlan,
    base_seconds_for_job: &dyn Fn(i64, i64) -> Option<f64>,
    profile_for_blueprint: &dyn Fn(i64) -> EfficiencyProfile,
) -> Option<f64> {
    let mut total_seconds = 0.0f64;
    for job in &plan.jobs {
        let base = base_seconds_for_job(job.blueprint_type_id, job.production_activity_id)?;
        total_seconds += job_seconds(base, job.runs, profile_for_blueprint(job.blueprint_type_id))?;
    }
    Some(total_seconds / 3600.0)
}

fn adjusted_walk(
    industry_data: &IndustryRef,
    node: &ChainNode,
    demanded: i64,
    buy_type_ids: &HashSet<i64>,
    profile_for_blueprint: &dyn Fn(i64) -> EfficiencyProfile,
    requirements: &mut basket::Requirements,
) -> Option<()> {
    requirements.add(node, demanded)?;
    let built = node.kind == ChainNodeKind::Produced && !buy_type_ids.contains(&node.type_id);
    if !built {
        let entry = requirements.purchases.entry(node.type_id).or_insert(0);
        *entry = entry.checked_add(demanded)?;
        return Some(());
    }
    let candidates = industry_data.blueprints_producing(node.type_id);
    if candidates.len() != 1 {
        return None;
    }
    let blueprint = candidates[0];
    let product_row = industry_data.product_row_for(blueprint, node.type_id)?;
    let activity = node.production_activity_id?;
    let materials = match activity {
        MANUFACTURING_ACTIVITY_ID => industry_data.manufacturing_materials(blueprint)?,
        REACTION_ACTIVITY_ID => industry_data.reaction_materials(blueprint)?,
        _ => return None,
    };
    let per_run: Vec<(i64, i64)> = materials
        .iter()
        .map(|row| (row.material_type_id, row.quantity))
        .collect();
    if demanded < 1 || product_row.quantity < 1 {
        return None;
    }
    let runs = (demanded - 1) / product_row.quantity + 1;
    for &(type_id, quantity) in &per_run {
        let units = requirements.job_value_units.entry(type_id).or_insert(0);
        *units = units.checked_add(quantity.checked_mul(runs)?)?;
    }
    let adjusted =
        adjusted_job_materials(activity, &per_run, runs, profile_for_blueprint(blueprint))?;
    let adjusted_by_type: BTreeMap<i64, i64> = adjusted.into_iter().collect();
    for child in &node.dependencies {
        let child_demand = adjusted_by_type.get(&child.type_id).copied()?;
        adjusted_walk(
            industry_data,
            child,
            child_demand,
            buy_type_ids,
            profile_for_blueprint,
            requirements,
        )?;
    }
    Some(())
}

/// Purchase quantities after ME/rig adjustment, propagated
/// top-down over the tree's topology with per-blueprint
/// profiles. With all-zero profiles this reproduces
/// [`crate::production_chain::build_plan`]'s purchases exactly
/// (asserted as the oracle): efficiency is a labelled estimate
/// layer over the shipped quantity truth, never a second truth.
pub fn adjusted_purchases(
    industry_data: &IndustryRef,
    tree: &ChainNode,
    buy_type_ids: &HashSet<i64>,
    profile_for_blueprint: &dyn Fn(i64) -> EfficiencyProfile,
) -> Option<Vec<(i64, i64)>> {
    Some(
        adjusted_requirements(industry_data, tree, buy_type_ids, profile_for_blueprint)?
            .purchases
            .into_iter()
            .collect(),
    )
}

/// Collect all the quantities used by the same adjusted walk. Intermediate
/// alternatives remain priced even when the current choice is Build.
pub fn adjusted_requirements(
    industry_data: &IndustryRef,
    tree: &ChainNode,
    buy_type_ids: &HashSet<i64>,
    profile_for_blueprint: &dyn Fn(i64) -> EfficiencyProfile,
) -> Option<basket::Requirements> {
    let mut requirements = basket::Requirements::new(tree.type_id);
    adjusted_walk(
        industry_data,
        tree,
        tree.quantity_required,
        buy_type_ids,
        profile_for_blueprint,
        &mut requirements,
    )?;
    Some(requirements)
}

/// Extra ISK of one purchase plan over another: what `buy` costs
/// less what `wait` costs (#693 buy-or-wait comparison).
///
/// Each list holds the whole amount its plan buys of a type, one
/// line per type, and is priced in full before the two totals are
/// compared. Asks get dearer as they fill, so pricing only the
/// difference between two amounts would price it at the cheapest
/// asks, which the rest of the amount already uses. A type both
/// plans buy in the same amount may be left out of both lists.
///
/// `ask_cost` prices one whole line and returns `None` when the
/// visible asks cannot fill it. One unpriced line, or a type
/// listed twice in one plan, makes the answer `None`, never a
/// partial sum.
pub fn swap_cost(
    ask_cost: &dyn Fn(i64, i64) -> Option<f64>,
    buy: &[(i64, i64)],
    wait: &[(i64, i64)],
) -> Option<f64> {
    let total = |lines: &[(i64, i64)]| -> Option<f64> {
        let mut sum = 0.0f64;
        let mut seen = HashSet::with_capacity(lines.len());
        for &(type_id, units) in lines {
            if type_id <= 0 || units < 1 || !seen.insert(type_id) {
                return None;
            }
            sum += ask_cost(type_id, units).filter(|cost| cost.is_finite() && *cost >= 0.0)?;
        }
        Some(sum)
    };
    let extra = total(buy)? - total(wait)?;
    extra.is_finite().then_some(extra)
}

/// Caller-supplied market parameters for one valuation. There
/// is deliberately no broker-fee rate: the product leg is an
/// instant sell into buy orders, which pays sales tax only
/// (#643 repair P2-2).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ValuationParams {
    pub accounting_level: i64,
    /// `None` when no System Cost Index is configured: job fees
    /// and net profit stay unknown rather than silently fee-free.
    pub job_rates: Option<JobFeeRates>,
}

/// One valued purchase line.
#[derive(Debug, Clone, PartialEq)]
pub struct PurchaseLine {
    pub type_id: i64,
    pub quantity: i64,
    pub quote: BatchQuote,
}

/// Full plan valuation. Every aggregate is `None` unless every
/// input it needs was actually quoted; `priced_buy_subtotal_isk`
/// is the only partial figure and is labelled a subtotal
/// wherever it renders.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanValuation {
    pub purchase_lines: Vec<PurchaseLine>,
    pub buy_cost_isk: Option<f64>,
    pub priced_buy_subtotal_isk: f64,
    pub unquoted_type_ids: Vec<i64>,
    pub product_quote: BatchQuote,
    pub sales_tax_rate: f64,
    pub sales_tax_isk: Option<f64>,
    pub product_revenue_net_isk: Option<f64>,
    pub job_fees_isk: Option<f64>,
    pub net_profit_isk: Option<f64>,
}

/// Value one build plan against loaded order books. `purchases`
/// is the (possibly efficiency-adjusted) buy list; job-fee EIV
/// is estimated from the plan jobs' direct materials at ask
/// VWAP, per the module docs. [`BuildPlan`] job materials are
/// unadjusted, which is the quantity the EIV counts.
pub fn value_plan(
    plan: &BuildPlan,
    purchases: &[(i64, i64)],
    product_type_id: i64,
    product_quantity: i64,
    books: &OrderBooks,
    params: ValuationParams,
) -> PlanValuation {
    let mut purchase_lines = Vec::with_capacity(purchases.len());
    let mut priced_subtotal = 0.0f64;
    let mut unquoted: Vec<i64> = Vec::new();
    for &(type_id, quantity) in purchases {
        let quote = quote_batch(books.asks_for(type_id), quantity);
        match quote.total_cost() {
            Some(cost) => priced_subtotal += cost,
            None => unquoted.push(type_id),
        }
        purchase_lines.push(PurchaseLine {
            type_id,
            quantity,
            quote,
        });
    }
    let buy_cost = unquoted.is_empty().then_some(priced_subtotal);

    // Instant sell into bids: sales tax only, no broker fee
    // (that fee is charged for placing an order) — P2-2.
    let product_quote = quote_batch(books.bids_for(product_type_id), product_quantity);
    let tax_rate = sales_tax_rate(params.accounting_level);
    let (sales_tax, revenue_net) = match product_quote.total_cost() {
        Some(gross) => {
            let tax = gross * tax_rate;
            (Some(tax), Some(gross - tax))
        }
        _ => (None, None),
    };

    let job_fees = params.job_rates.and_then(|rates| {
        let mut total = 0.0f64;
        for job in &plan.jobs {
            let mut eiv = 0.0f64;
            for &(type_id, quantity) in &job.materials {
                eiv += quote_batch(books.asks_for(type_id), quantity).total_cost()?;
            }
            total += rates.fee(eiv)?;
        }
        Some(total)
    });

    let net_profit = match (revenue_net, buy_cost, job_fees) {
        (Some(revenue), Some(cost), Some(fees)) => Some(revenue - cost - fees),
        _ => None,
    };

    PlanValuation {
        purchase_lines,
        buy_cost_isk: buy_cost,
        priced_buy_subtotal_isk: priced_subtotal,
        unquoted_type_ids: unquoted,
        product_quote,
        sales_tax_rate: tax_rate,
        sales_tax_isk: sales_tax,
        product_revenue_net_isk: revenue_net,
        job_fees_isk: job_fees,
        net_profit_isk: net_profit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::production_chain::{build_chain, build_plan, JobLine};

    fn lvl(price: f64, volume: i64) -> BookLevel {
        BookLevel { price, volume }
    }

    #[test]
    fn shopping_interchange_only_prices_executable_station_depth() {
        let order = |location_id, price, volume_remain, min_volume, is_buy_order| RegionalOrder {
            location_id,
            type_id: 34,
            price,
            volume_remain,
            min_volume,
            is_buy_order,
            ..Default::default()
        };
        let orders = [
            order(1, 2.0, 7, 1, false),
            order(1, 1.0, 2, 1, false),
            order(2, 0.1, 200, 1, false),
            order(1, 0.5, 4, 1, true),
            order(1, 0.7, 20, 8, true),
            order(1, f64::NAN, 1, 1, true),
        ];
        let buy = station_fill(&orders, 1, 34, 6, false);
        assert!(buy.complete);
        assert_eq!(buy.total_cost, 10.0);
        let sell = station_fill(&orders, 1, 34, 6, true);
        assert_eq!(
            (sell.filled, sell.total_cost, sell.complete),
            (4, 2.0, false)
        );
        assert_eq!(station_fill(&orders, 1, 35, 6, false).filled, 0);
    }

    fn approx(actual: f64, expected: f64) -> bool {
        (actual - expected).abs() < 1e-6
    }

    #[test]
    fn vwap_walk_is_slippage_aware_across_levels() {
        let asks = [lvl(10.0, 5), lvl(12.0, 5), lvl(20.0, 10)];
        // 8 units: 5 @ 10 + 3 @ 12 = 86 ISK, VWAP 10.75.
        let fill = walk_book(&asks, 8);
        assert!(fill.complete);
        assert_eq!(fill.filled, 8);
        assert!(approx(fill.total_cost, 86.0));
        assert!(approx(fill.vwap.expect("vwap"), 10.75));
        assert_eq!(fill.levels_consumed, 2);
        // Exactly the book depth: 50 + 60 + 200 = 310.
        let fill = walk_book(&asks, 20);
        assert!(fill.complete);
        assert!(approx(fill.total_cost, 310.0));
    }

    #[test]
    fn partial_depth_exhaustion_is_quote_needed_never_extrapolated() {
        let asks = [lvl(10.0, 5), lvl(12.0, 5)];
        let fill = walk_book(&asks, 25);
        assert!(!fill.complete);
        assert_eq!(fill.filled, 10);
        assert!(approx(fill.total_cost, 110.0));
        match quote_batch(&asks, 25) {
            BatchQuote::QuoteNeeded { wanted, filled } => {
                assert_eq!((wanted, filled), (25, 10));
            }
            other => panic!("expected QuoteNeeded, got {other:?}"),
        }
        assert_eq!(quote_batch(&asks, 25).total_cost(), None);
        // Empty book: same badge, zero filled.
        match quote_batch(&[], 3) {
            BatchQuote::QuoteNeeded { wanted, filled } => {
                assert_eq!((wanted, filled), (3, 0));
            }
            other => panic!("expected QuoteNeeded, got {other:?}"),
        }
        // Invalid levels are skipped, not priced as free units:
        // only the 9.0 x4 level is real, so 4 units cost 36.
        let messy = [lvl(f64::NAN, 5), lvl(10.0, 0), lvl(-1.0, 9), lvl(9.0, 4)];
        let fill = walk_book(&messy, 4);
        assert!(fill.complete);
        assert!(approx(fill.total_cost, 36.0));
        assert_eq!(MARKET_QUOTE_NEEDED_LABEL, "Market Quote Needed");
    }

    #[test]
    fn books_from_orders_sorts_best_first_and_filters_junk() {
        let order = |type_id: i64, price: f64, volume: i64, buy: bool| RegionalOrder {
            type_id,
            price,
            volume_remain: volume,
            is_buy_order: buy,
            ..Default::default()
        };
        let orders = vec![
            order(34, 12.0, 5, false),
            order(34, 10.0, 5, false),
            order(34, 9.0, 2, true),
            order(34, 11.0, 2, true),
            order(35, 1.0, 1, false),
            order(34, -3.0, 100, false),
            order(34, 1.0, 0, false),
            order(0, 1.0, 5, false),
        ];
        let books = OrderBooks::from_orders(&orders);
        let asks: Vec<f64> = books.asks_for(34).iter().map(|l| l.price).collect();
        assert_eq!(asks, vec![10.0, 12.0]);
        let bids: Vec<f64> = books.bids_for(34).iter().map(|l| l.price).collect();
        assert_eq!(bids, vec![11.0, 9.0]);
        assert_eq!(books.asks_for(35).len(), 1);
        assert!(books.asks_for(999).is_empty());
    }

    #[test]
    fn sales_tax_literals_for_every_accounting_level() {
        // 7.5% base, -11% relative per level, hand-computed.
        let expected = [0.075, 0.06675, 0.0585, 0.05025, 0.042, 0.03375];
        for (level, rate) in expected.iter().enumerate() {
            assert!(approx(sales_tax_rate(level as i64), *rate), "level {level}");
        }
        // Out-of-range levels clamp to the trainable range.
        assert!(approx(sales_tax_rate(9), 0.03375));
        assert!(approx(sales_tax_rate(-2), 0.075));
        assert!(approx(BASE_SALES_TAX_RATE, 0.075));
    }

    #[test]
    fn me_te_and_rig_multipliers_match_hand_arithmetic() {
        let me10 = EfficiencyProfile {
            me_percent: 10,
            ..Default::default()
        };
        // 100/run x 10 runs = 1000, ME 10% -> exactly 900.
        assert_eq!(adjusted_material_qty(100, 10, me10), Some(900));
        // One-per-run floor: 1/run x 10 at ME 10% would be 9.
        assert_eq!(adjusted_material_qty(1, 10, me10), Some(10));
        // Athanor T1 rig 2.4%: ceil(100 * 0.976) = ceil(97.6) = 98.
        let rigged = EfficiencyProfile {
            rig_material_bonus: 0.024,
            ..Default::default()
        };
        assert_eq!(adjusted_material_qty(100, 1, rigged), Some(98));
        // Stacked ME + rig: ceil(1000 * 0.9 * 0.976) = ceil(878.4).
        let stacked = EfficiencyProfile {
            me_percent: 10,
            rig_material_bonus: 0.024,
            ..Default::default()
        };
        assert_eq!(adjusted_material_qty(100, 10, stacked), Some(879));
        // Invalid profiles refuse instead of guessing.
        assert_eq!(
            adjusted_material_qty(
                100,
                1,
                EfficiencyProfile {
                    me_percent: 11,
                    ..Default::default()
                }
            ),
            None
        );
        // TE 20% on a 600 s blueprint, 10 runs: 6000 * 0.8 = 4800.
        let te20 = EfficiencyProfile {
            te_percent: 20,
            ..Default::default()
        };
        assert!(approx(job_seconds(600.0, 10, te20).expect("secs"), 4800.0));
        // Reactions round up like manufacturing:
        // 7/run x 2 runs at 4% -> ceil(14 * 0.96 = 13.44) = 14.
        let refinery = EfficiencyProfile {
            rig_material_bonus: 0.04,
            ..Default::default()
        };
        assert_eq!(
            adjusted_job_materials(REACTION_ACTIVITY_ID, &[(34, 7)], 2, refinery),
            Some(vec![(34, 14)])
        );
        assert_eq!(
            adjusted_job_materials(MANUFACTURING_ACTIVITY_ID, &[(34, 100)], 10, me10),
            Some(vec![(34, 900)])
        );
        assert_eq!(adjusted_job_materials(8, &[(34, 1)], 1, me10), None);
    }

    #[test]
    fn job_fee_adds_facility_tax_and_scc_surcharge_to_the_index() {
        // NPC station: 2,000,000 EIV x (8.42% + 0.25% + 4%)
        // = 168,400 + 5,000 + 80,000 = 253,400 ISK.
        let station = JobFeeRates::npc_station(0.0842);
        assert!(approx(station.fee(2_000_000.0).expect("fee"), 253_400.0));
        // A zero index still pays both taxes: 85,000 ISK.
        assert!(approx(
            JobFeeRates::npc_station(0.0).fee(2_000_000.0).expect("fee"),
            85_000.0
        ));
        // Sotiyo with a 5% bonus, owner tax 1%: the bonus reduces the
        // index only. 2,000,000 x (8.42% x 0.95 + 1% + 4%)
        // = 159,980 + 20,000 + 80,000 = 259,980 ISK.
        let sotiyo = JobFeeRates {
            structure_cost_bonus: 0.05,
            facility_tax: 0.01,
            ..station
        };
        assert!(approx(sotiyo.fee(2_000_000.0).expect("fee"), 259_980.0));
        assert_eq!(station.fee(0.0), Some(0.0));
        assert_eq!(station.fee(-1.0), None);
        assert_eq!(station.fee(f64::INFINITY), None);
        for bad in [-0.01, 1.01, f64::NAN, f64::INFINITY] {
            for rates in [
                JobFeeRates::npc_station(bad),
                JobFeeRates {
                    structure_cost_bonus: bad,
                    ..station
                },
                JobFeeRates {
                    facility_tax: bad,
                    ..station
                },
                JobFeeRates {
                    scc_surcharge: bad,
                    ..station
                },
            ] {
                assert_eq!(rates.fee(100.0), None, "{rates:?}");
            }
        }
    }

    #[test]
    fn material_qty_rounds_to_two_decimals_before_ceiling_bruteforce() {
        // Independent exact reference (review P3-1): EVE computes
        // ceil(round2(total * (1-ME) * (1-rig))). Computed here
        // in exact integer rationals — rigs 2% = 1/50, 2.4% =
        // 3/125, 4.2% = 21/500 — round-half-up at the 2-decimal
        // step, one-per-run floor at runs = 1.
        fn reference(total: i64, me_percent: i64, rig_num: i128, rig_den: i128) -> i64 {
            // scaled * 100 = total*(100-me)*(den-num)/den exactly.
            let num = i128::from(total) * i128::from(100 - me_percent) * (rig_den - rig_num);
            let rounded100 = (2 * num + rig_den) / (2 * rig_den);
            let ceiled = (rounded100 + 99) / 100;
            (ceiled as i64).max(1)
        }
        // The review's witness: 119 at a 4.2% rig is 114.002,
        // which rounds to 114.00 and ceils to 114 (a bare ceil
        // of the unrounded product wrongly gives 115).
        assert_eq!(
            adjusted_material_qty(
                119,
                1,
                EfficiencyProfile {
                    rig_material_bonus: 0.042,
                    ..Default::default()
                }
            ),
            Some(114)
        );
        for (rig, num, den) in [(0.02f64, 1i128, 50i128), (0.024, 3, 125), (0.042, 21, 500)] {
            for me in [0i64, 5, 10] {
                let profile = EfficiencyProfile {
                    me_percent: me,
                    rig_material_bonus: rig,
                    ..Default::default()
                };
                for total in 1..=5_000i64 {
                    assert_eq!(
                        adjusted_material_qty(total, 1, profile),
                        Some(reference(total, me, num, den)),
                        "total={total} me={me} rig={rig}"
                    );
                }
            }
        }
    }

    fn fixture() -> IndustryRef {
        let json = r#"{"materials":[{"typeId":100,"activityId":1,"materialTypeId":200,"quantity":2},{"typeId":100,"activityId":1,"materialTypeId":34,"quantity":5},{"typeId":101,"activityId":11,"materialTypeId":34,"quantity":7}],"products":[{"typeId":100,"activityId":1,"productTypeId":300,"quantity":1},{"typeId":101,"activityId":11,"productTypeId":200,"quantity":10}]}"#;
        IndustryRef::from_json(json).expect("fixture loads")
    }

    #[test]
    fn zero_efficiency_adjustment_reproduces_the_plan_oracle() {
        let fx = fixture();
        let tree = build_chain(&fx, 300, 6).expect("300 x6");
        let zero = |_blueprint: i64| EfficiencyProfile::default();
        for buy in [HashSet::new(), [200].into_iter().collect()] {
            let plan = build_plan(&fx, &tree, &buy).expect("plan");
            let adjusted = adjusted_purchases(&fx, &tree, &buy, &zero).expect("adjusted");
            assert_eq!(adjusted, plan.purchases);
        }
    }

    #[test]
    fn me_adjustment_propagates_through_the_intermediate() {
        let fx = fixture();
        let tree = build_chain(&fx, 300, 6).expect("300 x6");
        // ME 10 only on blueprint 100 (the root job): root needs
        // ceil(12 * 0.9) = 11 of intermediate 200 and
        // ceil(30 * 0.9) = 27 of raw 34. Demand 11 for 200 is
        // still 2 reaction runs -> 14 more of 34 at zero bonus.
        // Total raw purchase: 27 + 14 = 41 (vs 44 unadjusted).
        let profile = |blueprint: i64| {
            if blueprint == 100 {
                EfficiencyProfile {
                    me_percent: 10,
                    ..Default::default()
                }
            } else {
                EfficiencyProfile::default()
            }
        };
        let adjusted = adjusted_purchases(&fx, &tree, &HashSet::new(), &profile).expect("adjusted");
        assert_eq!(adjusted, vec![(34, 41)]);
        // The job value still counts the unresearched materials:
        // 12 of 200 and 30 + 14 of 34. ME never lowers the fee base.
        let needs =
            adjusted_requirements(&fx, &tree, &HashSet::new(), &profile).expect("requirements");
        assert_eq!(needs.quantities[&200], 11);
        assert_eq!(needs.quantities[&34], 41);
        assert_eq!(needs.job_value_units, BTreeMap::from([(34, 44), (200, 12)]));
        // Buying the intermediate leaves only the root job's materials.
        let needs = adjusted_requirements(&fx, &tree, &[200].into_iter().collect(), &profile)
            .expect("requirements");
        assert_eq!(needs.job_value_units, BTreeMap::from([(34, 30), (200, 12)]));
    }

    fn stacked_valuation() -> PlanValuation {
        // Hand-stacked scenario, every figure computed by hand:
        // - Buy 100 of type 34 through asks 2.0 x60, 3.0 x60:
        //   120 + 120 = 240 ISK buy cost.
        // - One job whose direct materials are that same 100 of
        //   34: EIV proxy 240 at an NPC station with SCI 5%:
        //   240 x (5% + 0.25% + 4%) = 22.2 ISK job fee.
        // - Instant-sell 4 of product 300 into bids 100 x10:
        //   gross 400. NO broker fee (instant sells pay none,
        //   P2-2); Accounting V tax 3.375% = 13.5; net revenue
        //   386.5. Net profit 386.5-240-22.2 = 124.3.
        let plan = BuildPlan {
            jobs: vec![JobLine {
                product_type_id: 300,
                blueprint_type_id: 100,
                production_activity_id: 1,
                runs: 4,
                output_quantity: 4,
                materials: vec![(34, 100)],
            }],
            purchases: vec![(34, 100)],
            total_runs: 4,
        };
        let mut books = OrderBooks::default();
        books.asks.insert(34, vec![lvl(2.0, 60), lvl(3.0, 60)]);
        books.bids.insert(300, vec![lvl(100.0, 10)]);
        value_plan(
            &plan,
            &plan.purchases.clone(),
            300,
            4,
            &books,
            ValuationParams {
                accounting_level: 5,
                job_rates: Some(JobFeeRates::npc_station(0.05)),
            },
        )
    }

    #[test]
    fn valuation_stacks_vwap_tax_and_sci_literally() {
        let v = stacked_valuation();
        assert!(approx(v.buy_cost_isk.expect("buy cost"), 240.0));
        assert!(approx(v.priced_buy_subtotal_isk, 240.0));
        assert!(v.unquoted_type_ids.is_empty());
        assert!(approx(v.sales_tax_rate, 0.03375));
        assert!(approx(v.sales_tax_isk.expect("tax"), 13.5));
        // Instant sell: gross 400 - tax 13.5 = 386.5, no broker fee.
        assert!(approx(v.product_revenue_net_isk.expect("revenue"), 386.5));
        assert!(approx(v.job_fees_isk.expect("job fees"), 22.2));
        assert!(approx(v.net_profit_isk.expect("net profit"), 124.3));
        assert_eq!(v.purchase_lines.len(), 1);
        assert!(approx(
            v.purchase_lines[0].quote.unit_vwap().expect("vwap"),
            2.4
        ));
    }

    #[test]
    fn missing_books_badge_instead_of_zero_isk() {
        let plan = BuildPlan {
            jobs: vec![],
            purchases: vec![(34, 10), (35, 5)],
            total_runs: 0,
        };
        let mut books = OrderBooks::default();
        books.asks.insert(34, vec![lvl(2.0, 100)]);
        // Type 35 has no loaded book at all; product 300 neither.
        let v = value_plan(
            &plan,
            &plan.purchases.clone(),
            300,
            1,
            &books,
            ValuationParams {
                accounting_level: 0,
                job_rates: Some(JobFeeRates::npc_station(0.05)),
            },
        );
        assert_eq!(v.buy_cost_isk, None);
        assert!(approx(v.priced_buy_subtotal_isk, 20.0));
        assert_eq!(v.unquoted_type_ids, vec![35]);
        assert!(v.purchase_lines[1].quote.is_quote_needed());
        assert!(v.product_quote.is_quote_needed());
        assert_eq!(v.product_revenue_net_isk, None);
        assert_eq!(v.net_profit_isk, None);
        // No SCI loaded: fees unknown even with everything priced.
        let v2 = value_plan(
            &plan,
            &[(34, 10)],
            300,
            1,
            &books,
            ValuationParams {
                accounting_level: 0,
                job_rates: None,
            },
        );
        assert!(approx(v2.buy_cost_isk.expect("priced"), 20.0));
        assert_eq!(v2.job_fees_isk, None);
    }

    #[test]
    fn slot_hours_need_every_job_time() {
        let plan = BuildPlan {
            jobs: vec![
                JobLine {
                    product_type_id: 300,
                    blueprint_type_id: 100,
                    production_activity_id: 1,
                    runs: 10,
                    output_quantity: 10,
                    materials: vec![],
                },
                JobLine {
                    product_type_id: 200,
                    blueprint_type_id: 101,
                    production_activity_id: 11,
                    runs: 2,
                    output_quantity: 20,
                    materials: vec![],
                },
            ],
            purchases: vec![],
            total_runs: 12,
        };
        let zero = |_blueprint: i64| EfficiencyProfile::default();
        // 600s x10 + 1800s x2 = 9600s = 2.666.. hours. The
        // lookup is keyed by (blueprint, production activity):
        // a time filed under the wrong activity must not count.
        let hours = plan_slot_hours(
            &plan,
            &|blueprint, activity| match (blueprint, activity) {
                (100, 1) => Some(600.0),
                (101, 11) => Some(1800.0),
                _ => None,
            },
            &zero,
        )
        .expect("all times known");
        assert!(approx(hours, 9600.0 / 3600.0));
        // One missing time voids the total honestly.
        assert_eq!(
            plan_slot_hours(
                &plan,
                &|blueprint, _activity| (blueprint == 100).then_some(600.0),
                &zero
            ),
            None
        );
        // Wrong-activity times void it too.
        assert_eq!(
            plan_slot_hours(
                &plan,
                &|_blueprint, activity| (activity == 3).then_some(600.0),
                &zero
            ),
            None
        );
    }

    #[test]
    fn profile_from_owned_blueprint_clamps_to_eve_ranges() {
        let blueprint = CharacterBlueprint {
            material_efficiency: 8,
            time_efficiency: 14,
            ..Default::default()
        };
        let profile = EfficiencyProfile::from_blueprint(&blueprint, 0.024, 0.0);
        assert_eq!(profile.me_percent, 8);
        assert_eq!(profile.te_percent, 14);
        assert!(approx(profile.rig_material_bonus, 0.024));
        let wild = CharacterBlueprint {
            material_efficiency: 99,
            time_efficiency: -4,
            ..Default::default()
        };
        let profile = EfficiencyProfile::from_blueprint(&wild, 0.0, 0.0);
        assert_eq!((profile.me_percent, profile.te_percent), (10, 0));
    }

    #[test]
    fn production_deadline_swap_cost_needs_every_line_priced() {
        let ask = |type_id: i64, units: i64| match type_id {
            1 => Some(100.0 * units as f64),
            2 => Some(5.0 * units as f64),
            3 => Some(f64::NAN),
            4 => Some(-1.0),
            _ => None,
        };
        // Four of type 1 bought in place of forty of type 2.
        assert_eq!(swap_cost(&ask, &[(1, 4)], &[(2, 40)]), Some(200.0));
        // Buying can be cheaper than the inputs it replaces.
        assert_eq!(swap_cost(&ask, &[(2, 1)], &[(1, 1)]), Some(-95.0));
        assert_eq!(swap_cost(&ask, &[], &[]), Some(0.0));
        // One unpriced, unusable or malformed line prices nothing.
        for (added, removed) in [
            (vec![(1, 4), (9, 1)], vec![]),
            (vec![(1, 4)], vec![(9, 1)]),
            (vec![(3, 1)], vec![]),
            (vec![(4, 1)], vec![]),
            (vec![(0, 1)], vec![]),
            (vec![(1, 0)], vec![]),
            // One type on two lines would use the same asks twice.
            (vec![(1, 2), (1, 2)], vec![]),
            (vec![], vec![(2, 20), (2, 4)]),
        ] {
            assert_eq!(swap_cost(&ask, &added, &removed), None);
        }
    }

    #[test]
    fn production_deadline_swap_cost_prices_each_plans_whole_quantity_across_the_asks() {
        // Ore is asked at 5 for the first 20 units and 50 for the
        // next four. A part is asked at 100, with ten on the book.
        let asks = |ore_on_book: i64| {
            move |type_id: i64, units: i64| match type_id {
                34 if units <= ore_on_book => {
                    Some(5.0 * units.min(20) as f64 + 50.0 * (units - 20).max(0) as f64)
                }
                3004 if units <= 10 => Some(100.0 * units as f64),
                _ => None,
            }
        };
        // Waiting buys 24 ore: 100 + 200. Buying four parts buys 20
        // ore and the parts: 100 + 400. Buying costs 200 more.
        let (buy, wait) = (vec![(34, 20), (3004, 4)], vec![(34, 24)]);
        assert_eq!(swap_cost(&asks(24), &buy, &wait), Some(200.0));
        // Pricing just the four-ore difference would use the asks at
        // 5 that the other 20 already take, and say 380.
        assert_eq!(swap_cost(&asks(24), &[(3004, 4)], &[(34, 4)]), Some(380.0));
        // With 20 ore on the book the waiting plan cannot be filled.
        // There is nothing to compare, so nothing is quoted.
        assert_eq!(swap_cost(&asks(20), &buy, &wait), None);
        assert_eq!(swap_cost(&asks(23), &buy, &wait), None);
    }

    #[test]
    fn activity_returns_cents_depth_skips_expired_unreadable_and_oversized_lots() {
        let now = 1_795_867_200; // 2026-11-28 12:00 UTC
        let order =
            |id, price, volume_remain, min_volume, buy, issued: &str, duration| RegionalOrder {
                order_id: id,
                location_id: 1,
                type_id: 34,
                price,
                volume_remain,
                min_volume,
                is_buy_order: buy,
                issued: issued.into(),
                duration,
                ..Default::default()
            };
        let fresh = "2026-11-27T12:00:00Z";
        let orders = [
            order(1, 5.0, 10, 1, true, fresh, 90),
            // Expired yesterday: never sets the price.
            order(2, 9.0, 100, 1, true, "2026-08-01T00:00:00Z", 30),
            // No readable issue date: not counted.
            order(3, 8.0, 100, 1, true, "soon", 90),
            // Needs 50 at once, more than is left to sell after order 1.
            order(4, 4.5, 60, 50, true, fresh, 90),
            order(5, 4.0, 30, 1, true, fresh, 90),
            order(6, 6.0, 30, 1, false, fresh, 90),
        ];
        let sell = station_fill_cents(&orders, 1, 34, 25, true, now).unwrap();
        assert_eq!(
            sell,
            CentsFill {
                wanted: 25,
                filled: 25,
                cents: 10 * 500 + 15 * 400
            }
        );
        assert!(sell.complete());
        let thin = station_fill_cents(&orders, 1, 34, 100, true, now).unwrap();
        // 10 at 5.00, then order 4 takes 60 (its minimum is 50), then 30 at 4.00.
        assert_eq!(
            (thin.filled, thin.cents),
            (100, 10 * 500 + 60 * 450 + 30 * 400)
        );
        let deeper = station_fill_cents(&orders, 1, 34, 200, true, now).unwrap();
        assert_eq!(deeper.filled, 100);
        assert!(!deeper.complete());
        let buy = station_fill_cents(&orders, 1, 34, 5, false, now).unwrap();
        assert_eq!(buy.cents, 3_000);
        assert_eq!(
            station_fill_cents(&orders, 0, 34, 5, false, now)
                .unwrap()
                .filled,
            0
        );
        assert!(!station_fill_cents(&orders, 1, 34, 0, true, now)
            .unwrap()
            .complete());
        let huge = [order(9, 1e9, 1_000_000, 1, true, fresh, 90)];
        assert_eq!(station_fill_cents(&huge, 1, 34, 1_000_000, true, now), None);
        assert!(order_live(&orders[0], now));
        assert!(!order_live(&orders[1], now));
        assert!(!order_live(&orders[2], now));
    }

    #[test]
    fn activity_returns_orders_issued_after_the_quote_or_expired_by_it_never_count() {
        let now = 1_795_867_200; // 2026-11-28 12:00:00 UTC
        let at = |secs: i64| {
            chrono::DateTime::from_timestamp(secs, 0)
                .unwrap()
                .to_rfc3339()
        };
        let bid = |issued: i64, duration: i64| RegionalOrder {
            order_id: 1,
            location_id: 1,
            type_id: 34,
            price: 10.0,
            volume_remain: 5,
            min_volume: 1,
            is_buy_order: true,
            issued: at(issued),
            duration,
            ..Default::default()
        };
        // Issued exactly at the quote, or a clock skew up to 30 s ahead.
        assert!(order_live(&bid(now, 1), now));
        assert!(order_live(&bid(now + ORDER_CLOCK_SKEW_SECS, 1), now));
        // Past the skew, and two minutes ahead, the bid is not on the market.
        assert!(!order_live(&bid(now + ORDER_CLOCK_SKEW_SECS + 1, 1), now));
        assert!(!order_live(&bid(now + 120, 90), now));
        // Expiry: live a second before it, gone at it.
        assert!(order_live(&bid(now - 86_400 + 1, 1), now));
        assert!(!order_live(&bid(now - 86_400, 1), now));
        // A future bid adds nothing to a fill; the issued-now bid fills it.
        let book = [
            RegionalOrder {
                order_id: 2,
                price: 50.0,
                ..bid(now + 120, 90)
            },
            bid(now, 90),
        ];
        let fill = station_fill_cents(&book, 1, 34, 10, true, now).unwrap();
        assert_eq!((fill.filled, fill.cents), (5, 5_000));
    }
}
