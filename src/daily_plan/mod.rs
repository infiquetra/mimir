//! Today's plan: what to buy, build, haul and list across every pilot,
//! chosen together so that cash, minutes, order slots and job slots all go
//! where they earn most.
//!
//! The planner only reads what is known this morning: the live order book,
//! trade history up to yesterday, and the player's own pilots, blueprints,
//! stock, orders and cash. It does not forecast prices. Costs and fees come
//! from the same functions the rest of the app uses
//! ([`crate::trade_calculator`] and [`crate::industry_dag::make_vs_buy`]).
//!
//! Every line is advice for a person to act on. Nothing here talks to the
//! game client, and nothing places an order.
//!
//! Pure computation: no egui, no `AppState`, no network, no database. It
//! logs nothing; the caller logs once per plan.

pub mod allocate;
pub mod quote;
mod steps;
pub mod trust;

use std::collections::{BTreeMap, HashMap};

use crate::industry_dag::make_vs_buy::{
    adjusted_job_materials, job_seconds, EfficiencyProfile, JobFeeRates,
};
use crate::names::industry_ref::{IndustryRef, MANUFACTURING_ACTIVITY_ID};
use crate::trade_calculator::SaleFees;
use allocate::{allocate, Choice, Resources};
pub use quote::{Day, Quote, Side};
use trust::{Signs, Trust, Way};

/// Industry takes 4% and Advanced Industry 3% off every job per level.
/// <https://wiki.eveuniversity.org/Manufacturing>
pub fn job_time_factor(industry: i64, advanced_industry: i64) -> f64 {
    (1.0 - 0.04 * industry.clamp(0, 5) as f64) * (1.0 - 0.03 * advanced_industry.clamp(0, 5) as f64)
}

/// Orders one pilot may have open: 5, plus 4 per Trade level, 8 per Retail,
/// 16 per Wholesale and 32 per Tycoon.
/// <https://wiki.eveuniversity.org/Trading>
pub fn order_slots(trade: i64, retail: i64, wholesale: i64, tycoon: i64) -> usize {
    let level = |v: i64| v.clamp(0, 5) as usize;
    5 + 4 * level(trade) + 8 * level(retail) + 16 * level(wholesale) + 32 * level(tycoon)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pilot {
    pub id: i64,
    /// Trained levels by skill, for blueprint requirements.
    pub skills: BTreeMap<i64, i64>,
    /// Broker and tax rates of this pilot, with `relists` left at zero.
    pub fees: SaleFees,
    pub order_slots: usize,
    pub job_slots: usize,
    /// Job time after Industry and Advanced Industry.
    pub time_factor: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OwnedBlueprint {
    pub item_id: i64,
    pub type_id: i64,
    pub owner: i64,
    /// `None` for an original.
    pub runs: Option<i64>,
    pub me: i64,
    pub te: i64,
    /// A job already holds this copy.
    pub busy: bool,
}

/// Goods the player holds and wants to sell.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Holding {
    pub type_id: i64,
    pub units: i64,
    /// What one unit cost, fees included.
    pub unit_cost: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OpenOrder {
    pub id: i64,
    pub owner: i64,
    pub type_id: i64,
    pub buy: bool,
    pub price: f64,
    pub units: i64,
    /// Days since the order was placed or last changed.
    pub idle_days: f64,
}

/// Units on their way out of a running job.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InProduction {
    pub type_id: i64,
    pub units: i64,
    pub unit_cost: f64,
    pub owner: i64,
}

/// Everything the player has this morning, at the home market.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Account {
    pub cash: f64,
    pub minutes: f64,
    /// Largest load one trip can carry, in cubic metres.
    pub hold_m3: f64,
    pub pilots: Vec<Pilot>,
    pub blueprints: Vec<OwnedBlueprint>,
    pub holdings: Vec<Holding>,
    pub orders: Vec<OpenOrder>,
    pub production: Vec<InProduction>,
}

/// Another hub the player could haul to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Away {
    pub name: String,
    pub jumps: u32,
    pub quotes: HashMap<i64, Quote>,
    /// Units the player already has listed there.
    pub listed: HashMap<i64, i64>,
    pub free_orders: usize,
}

/// What the market offers today.
pub struct Market<'a> {
    pub quotes: &'a HashMap<i64, Quote>,
    pub away: Option<&'a Away>,
    pub industry: &'a IndustryRef,
    pub job_fees: JobFeeRates,
    /// Packaged volume of one unit, when known.
    pub volume: &'a dyn Fn(i64) -> Option<f64>,
}

/// Minutes each action takes a person.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Minutes {
    pub place: f64,
    pub reprice: f64,
    pub cancel: f64,
    /// Buy the materials for one job, install it and collect it later.
    pub job: f64,
    /// One run between the market and the workshop next door, for each hold
    /// full of materials or finished goods.
    pub supply_run: f64,
    /// Dock, load and undock at each end of a trip.
    pub dock: f64,
    pub jump: f64,
}

impl Default for Minutes {
    fn default() -> Self {
        Self {
            place: 0.6,
            reprice: 0.25,
            cancel: 0.15,
            job: 2.0,
            supply_run: 5.0,
            dock: 2.0,
            jump: 0.9,
        }
    }
}

/// Choices the planner makes about how careful to be.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Policy {
    pub minutes: Minutes,
    /// Share of one side's daily trade a freshly placed best-priced order
    /// gets when nobody else is near the price, and how fast that falls
    /// with every competing order near it.
    ///
    /// Measured on 25,548 real orders in Jita (11 and 12 March 2025) that
    /// were just placed at the best price and then left alone.
    pub sell_alone: f64,
    pub sell_crowd: f64,
    pub buy_alone: f64,
    pub buy_crowd: f64,
    /// Smallest margin after fees, as a fraction of cost.
    pub least_margin: f64,
    /// Days of buying a small and a large order should cover. The large one
    /// needs more cash and saves order slots and minutes.
    pub cover_days: [f64; 2],
    /// Days of sales one build may fill.
    pub build_cover_days: f64,
    /// Largest part of the working capital in one item.
    pub largest_share: f64,
    /// Correct paper profit by what similar options really earned. Off only
    /// to measure what that correction is worth.
    pub learned: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            minutes: Minutes::default(),
            sell_alone: 0.24,
            sell_crowd: 0.05,
            buy_alone: 0.34,
            buy_crowd: 0.11,
            least_margin: 0.03,
            cover_days: [3.0, 7.0],
            build_cover_days: 5.0,
            largest_share: 0.25,
            learned: true,
        }
    }
}

impl Policy {
    /// Units per day a fresh best-priced sell order should sell.
    pub fn sells(&self, quote: &Quote, price: f64) -> f64 {
        self.sell_alone / (1.0 + self.sell_crowd * f64::from(quote.asks.near))
            * quote.from_sells
            * quote.reaches_up_to(price)
    }

    /// Units per day a fresh best-priced buy order should receive.
    pub fn buys(&self, quote: &Quote, price: f64) -> f64 {
        self.buy_alone / (1.0 + self.buy_crowd * f64::from(quote.bids.near))
            * quote.into_bids
            * quote.reaches_down_to(price)
    }
}

/// What a line asks the player to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Cancel {
        order: i64,
    },
    Reprice {
        order: i64,
        price: f64,
    },
    List {
        price: f64,
        units: i64,
    },
    Bid {
        price: f64,
        units: i64,
    },
    Build {
        blueprint: i64,
        runs: i64,
        units: i64,
        /// Materials to buy now, with the units and their cost.
        materials: Vec<(i64, i64, f64)>,
        fee: f64,
        days: f64,
    },
    /// Buy now at one hub, carry on today's trip and list at the other.
    Haul {
        units: i64,
        buy_cost: f64,
        price: f64,
        /// True for the way back: bought at the other hub, listed at home.
        homeward: bool,
    },
}

/// Why a line is in the plan. The numbers are the ones the choice used.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Reason {
    /// Expected profit per unit after every fee, corrected by what similar
    /// options really earned.
    pub unit_profit: f64,
    /// That profit as a fraction of the unit's cost.
    pub margin: f64,
    /// The margin today's prices show on paper.
    pub paper: f64,
    /// Units expected to sell per day, and the item's whole daily trade.
    pub sells_per_day: f64,
    pub market_per_day: f64,
    pub competitors: u32,
    /// Days until the money is back.
    pub days: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub type_id: i64,
    pub pilot: i64,
    pub step: Step,
    /// Expected profit once everything in this line is sold.
    pub profit: f64,
    pub cash: f64,
    pub minutes: f64,
    pub reason: Reason,
}

/// Which limit a little more of would raise the profit most.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Limit {
    #[default]
    None,
    Cash,
    Minutes,
    OrderSlots,
    JobSlots,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub lines: Vec<Line>,
    /// Expected profit of today's new lines once sold.
    pub profit: f64,
    /// Expected profit per day if the player keeps doing the chosen mix.
    pub per_day: f64,
    /// No mix of the same options could earn more per day than this.
    pub bound_per_day: f64,
    pub cash: f64,
    pub minutes: f64,
    /// Minutes of `minutes` spent on a trip to the other hub, if any.
    pub trip_minutes: f64,
    pub holding_back: Limit,
    /// Options that made money and options looked at.
    pub worthwhile: usize,
    pub considered: usize,
}

/// One option before the allocator sees it.
#[derive(Clone, Debug, PartialEq)]
pub enum Work {
    Trade {
        bid: f64,
        ask: f64,
        buys: f64,
        sells: f64,
        lot: i64,
    },
    Build {
        blueprint: usize,
        pilot: usize,
        runs: i64,
        units: i64,
        cost: f64,
        ask: f64,
        sells: f64,
        days: f64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub type_id: i64,
    pub work: Work,
    pub choice: Choice,
    pub reason: Reason,
}

/// Money tied up in the business: cash, buy orders, goods and jobs at cost.
pub fn working_capital(account: &Account) -> f64 {
    let escrow: f64 = account
        .orders
        .iter()
        .filter(|o| o.buy)
        .map(|o| o.price * o.units as f64)
        .sum();
    let goods: f64 = account
        .holdings
        .iter()
        .map(|h| h.unit_cost * h.units as f64)
        .sum();
    let jobs: f64 = account
        .production
        .iter()
        .map(|p| p.unit_cost * p.units as f64)
        .sum();
    account.cash + escrow + goods + jobs
}

/// The sale price the plan counts on: one tick under today's cheapest
/// competitor, and no higher than the item usually reaches in a day.
pub fn sale_price(quote: &Quote) -> Option<f64> {
    let today = quote.list_price()?;
    if quote.usual_high <= 0.0 {
        return None;
    }
    Some(today.min(quote.usual_high))
}

/// Expected return on cost, from the paper margin. `None` when the market
/// shows too little to judge.
pub fn expected_return(quote: &Quote, paper: f64, way: Way, policy: &Policy) -> Option<f64> {
    if !policy.learned {
        return Some(paper);
    }
    let signs = Signs::read(quote, paper)?;
    Some(Trust::bundled().earns(way, &signs))
}

/// Net ISK per unit from a listing of `units` at `price`, repriced
/// `relists` times.
fn net_per_unit(fees: SaleFees, price: f64, units: i64, relists: u32) -> Option<f64> {
    let gross = price * units as f64;
    let sale = SaleFees { relists, ..fees }.proceeds(gross)?;
    Some(sale.net / units as f64)
}

fn best_trader(account: &Account) -> Option<&Pilot> {
    let cost = |p: &Pilot| net_per_unit(p.fees, 1e6, 1, 1).unwrap_or(f64::MIN);
    account
        .pilots
        .iter()
        .max_by(|a, b| cost(a).total_cmp(&cost(b)).then(b.id.cmp(&a.id)))
}

/// Days one buy-and-resell lot takes beyond its buying days, and the part of
/// the whole cycle its cost is tied up, both as measured in the replays.
const TRADE_TAIL_DAYS: f64 = 2.0;
const TRADE_CASH_DAYS: f64 = 0.8;

fn trade_candidate(
    type_id: i64,
    quote: &Quote,
    fees: SaleFees,
    capital: f64,
    policy: &Policy,
    cover: f64,
    group: usize,
) -> Option<Candidate> {
    let bid = quote.bid_price()?;
    let ask = sale_price(quote)?;
    if ask <= bid {
        return None;
    }
    let buys = policy.buys(quote, bid);
    let sells = policy.sells(quote, ask);
    let pace = buys.min(sells);
    if pace <= 0.0 {
        return None;
    }
    // Cap the pace so one item never holds more than its share of the money.
    let cap = capital * policy.largest_share / (bid * cover);
    let pace = pace.min(cap);
    let lot = (pace * cover).round().max(1.0) as i64;
    let buy_cost = {
        let gross = bid * lot as f64;
        let fee =
            fees.listing_fee_cents(crate::trade_calculator::isk_cents(gross)?)? as f64 / 100.0;
        bid + fee / lot as f64
    };
    let relists = cover.round().max(1.0) as u32;
    let sale = net_per_unit(fees, ask, lot, relists)?;
    let paper = (sale - buy_cost) / buy_cost;
    if paper < policy.least_margin || lot as f64 * bid > capital * policy.largest_share {
        return None;
    }
    let margin = expected_return(quote, paper, Way::Trade, policy)?;
    if margin < policy.least_margin {
        return None;
    }
    let unit_profit = margin * buy_cost;
    let cost = buy_cost * lot as f64;
    let cycle = cover + TRADE_TAIL_DAYS;
    let minutes = 2.0 * policy.minutes.place + cover * policy.minutes.reprice;
    Some(Candidate {
        type_id,
        work: Work::Trade {
            bid,
            ask,
            buys,
            sells,
            lot,
        },
        choice: Choice {
            group,
            profit: unit_profit * lot as f64 / cycle,
            needs: Resources {
                cash: cost * TRADE_CASH_DAYS,
                minutes: minutes / cycle,
                orders: 1.2,
                jobs: 0.0,
            },
        },
        reason: Reason {
            unit_profit,
            margin,
            paper,
            sells_per_day: pace,
            market_per_day: quote.units_per_day,
            competitors: quote.asks.near,
            days: cycle,
        },
    })
}

/// Cubic metres a job moves in one direction: its materials in or its goods
/// out, whichever is more.
pub fn job_volume(market: &Market, product: i64, units: i64, materials: &[(i64, i64, f64)]) -> f64 {
    let of = |type_id: i64, units: i64| (market.volume)(type_id).unwrap_or(0.0) * units as f64;
    let inward: f64 = materials.iter().map(|m| of(m.0, m.1)).sum();
    inward.max(of(product, units))
}

/// Cost of `runs` runs bought from today's sell orders: `(materials, fee)`.
#[allow(clippy::type_complexity)]
pub fn job_cost(
    market: &Market,
    blueprint: &OwnedBlueprint,
    runs: i64,
) -> Option<(Vec<(i64, i64, f64)>, f64)> {
    let rows: Vec<(i64, i64)> = market
        .industry
        .manufacturing_materials(blueprint.type_id)?
        .iter()
        .map(|row| (row.material_type_id, row.quantity))
        .collect();
    let profile = EfficiencyProfile {
        me_percent: blueprint.me.clamp(0, 10),
        te_percent: blueprint.te.clamp(0, 20),
        rig_material_bonus: 0.0,
        rig_time_bonus: 0.0,
    };
    let needed = adjusted_job_materials(MANUFACTURING_ACTIVITY_ID, &rows, runs, profile)?;
    let mut materials = Vec::with_capacity(needed.len());
    let mut value = 0.0;
    for (&(type_id, units), &(_, per_run)) in needed.iter().zip(&rows) {
        let cost = market.quotes.get(&type_id)?.asks.take(units)?;
        value += cost * (per_run * runs) as f64 / units as f64;
        materials.push((type_id, units, cost));
    }
    let fee = market.job_fees.fee(value)?;
    Some((materials, fee))
}

fn can_run(pilot: &Pilot, industry: &IndustryRef, blueprint: i64) -> bool {
    industry
        .job_skills(blueprint, MANUFACTURING_ACTIVITY_ID)
        .is_some_and(|needs| {
            needs
                .iter()
                .all(|(skill, level)| pilot.skills.get(skill).copied().unwrap_or(0) >= *level)
        })
}

/// Job lengths offered to the allocator, in days of sales one job covers.
const BUILD_COVERS: [f64; 3] = [1.0, 3.0, 7.0];
/// A job is collected on the player's next session, so it holds its slot
/// for whole days.
const LONGEST_JOB_DAYS: f64 = 7.0;

fn build_candidates(
    account: &Account,
    market: &Market,
    capital: f64,
    policy: &Policy,
    index: usize,
    group: usize,
    out: &mut Vec<Candidate>,
) -> Option<()> {
    let blueprint = &account.blueprints[index];
    let owner = account
        .pilots
        .iter()
        .position(|p| p.id == blueprint.owner)?;
    let pilot = &account.pilots[owner];
    if !can_run(pilot, market.industry, blueprint.type_id) {
        return None;
    }
    let products = market.industry.manufacturing_products(blueprint.type_id)?;
    let product = products.first()?;
    let quote = market.quotes.get(&product.product_type_id)?;
    let ask = sale_price(quote)?;
    let sells = policy.sells(quote, ask);
    if sells <= 0.0 || product.quantity < 1 {
        return None;
    }
    let seconds = market
        .industry
        .activity_time_secs(blueprint.type_id, MANUFACTURING_ACTIVITY_ID)? as f64;
    let profile = EfficiencyProfile {
        me_percent: 0,
        te_percent: blueprint.te.clamp(0, 20),
        rig_material_bonus: 0.0,
        rig_time_bonus: 0.0,
    };
    let run_days = job_seconds(seconds, 1, profile)? * pilot.time_factor / 86_400.0;
    let mut last = 0;
    for cover in BUILD_COVERS {
        if cover > policy.build_cover_days + 2.0 {
            continue;
        }
        let mut runs = ((sells * cover) / product.quantity as f64).floor().max(1.0) as i64;
        runs = runs.min((LONGEST_JOB_DAYS / run_days).floor().max(1.0) as i64);
        if let Some(left) = blueprint.runs {
            runs = runs.min(left);
        }
        // One job never takes more than its share of the money.
        let Some((materials, fee)) = job_cost(market, blueprint, runs).or_else(|| {
            runs = (runs / 4).max(1);
            job_cost(market, blueprint, runs)
        }) else {
            continue;
        };
        let mut cost = materials.iter().map(|m| m.2).sum::<f64>() + fee;
        let room = capital * policy.largest_share;
        if cost > room {
            runs = (runs as f64 * room / cost).floor() as i64;
            if runs < 1 {
                continue;
            }
            let (materials, fee) = job_cost(market, blueprint, runs)?;
            cost = materials.iter().map(|m| m.2).sum::<f64>() + fee;
        }
        if runs == last {
            continue;
        }
        last = runs;
        let units = runs * product.quantity;
        let days = (run_days * runs as f64).ceil().max(1.0);
        let selling = units as f64 / sells;
        let relists = selling.ceil().clamp(1.0, 14.0) as u32 - 1;
        let Some(sale) = net_per_unit(pilot.fees, ask, units, relists) else {
            continue;
        };
        let unit_cost = cost / units as f64;
        let paper = (sale - unit_cost) / unit_cost;
        let Some(margin) = expected_return(quote, paper, Way::Build, policy) else {
            continue;
        };
        if paper < 0.0 || margin < policy.least_margin {
            continue;
        }
        let unit_profit = margin * unit_cost;
        // The next job starts when both the slot and the market are ready.
        let cycle = days.max(selling);
        out.push(Candidate {
            type_id: product.product_type_id,
            work: Work::Build {
                blueprint: index,
                pilot: owner,
                runs,
                units,
                cost,
                ask,
                sells,
                days,
            },
            choice: Choice {
                group,
                profit: unit_profit * units as f64 / cycle,
                needs: Resources {
                    cash: cost * (days + selling / 2.0) / cycle,
                    minutes: (policy.minutes.job + policy.minutes.place) / cycle
                        + policy.minutes.reprice * (selling / cycle).min(1.0),
                    orders: (selling / cycle).clamp(0.2, 1.0),
                    jobs: days / cycle,
                },
            },
            reason: Reason {
                unit_profit,
                margin,
                paper,
                sells_per_day: sells,
                market_per_day: quote.units_per_day,
                competitors: quote.asks.near,
                days: days + selling,
            },
        });
    }
    Some(())
}

/// Every way to make money at the home market that clears the least margin.
pub fn candidates(account: &Account, market: &Market, policy: &Policy) -> Vec<Candidate> {
    let capital = working_capital(account);
    let mut out = Vec::new();
    let mut group = 0;
    if let Some(trader) = best_trader(account) {
        let mut types: Vec<&i64> = market.quotes.keys().collect();
        types.sort_unstable();
        for type_id in types {
            let quote = &market.quotes[type_id];
            for cover in policy.cover_days {
                out.extend(trade_candidate(
                    *type_id,
                    quote,
                    trader.fees,
                    capital,
                    policy,
                    cover,
                    group,
                ));
            }
            group += 1;
        }
    }
    for index in 0..account.blueprints.len() {
        build_candidates(account, market, capital, policy, index, group, &mut out);
        group += 1;
    }
    out
}

/// The limit that would add most if there were a tenth more of it (at least
/// one more slot), found by choosing the mix again. `None` when nothing would
/// add half a percent.
fn bottleneck(choices: &[Choice], limits: Resources, profit: f64) -> Limit {
    if profit <= 0.0 {
        return Limit::None;
    }
    let slot = |n: f64| (n * 1.1).max(n + 1.0);
    let more = [
        (
            Limit::Cash,
            Resources {
                cash: limits.cash * 1.1,
                ..limits
            },
        ),
        (
            Limit::Minutes,
            Resources {
                minutes: limits.minutes * 1.1,
                ..limits
            },
        ),
        (
            Limit::OrderSlots,
            Resources {
                orders: slot(limits.orders),
                ..limits
            },
        ),
        (
            Limit::JobSlots,
            Resources {
                jobs: slot(limits.jobs),
                ..limits
            },
        ),
    ];
    more.into_iter()
        .map(|(limit, with)| (limit, allocate(choices, with).profit))
        .filter(|(_, better)| *better > profit * 1.005)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map_or(Limit::None, |(limit, _)| limit)
}

/// Today's plan.
pub fn plan(account: &Account, market: &Market, policy: &Policy) -> Plan {
    let found = candidates(account, market, policy);
    let limits = Resources {
        cash: working_capital(account),
        minutes: account.minutes,
        orders: account.pilots.iter().map(|p| p.order_slots).sum::<usize>() as f64,
        jobs: account.pilots.iter().map(|p| p.job_slots).sum::<usize>() as f64,
    };
    let choices: Vec<Choice> = found.iter().map(|c| c.choice).collect();
    let mix = allocate(&choices, limits);
    let sized: Vec<(Candidate, f64)> = found
        .iter()
        .cloned()
        .zip(mix.sizes.iter().copied())
        .collect();
    let mut plan = steps::today(account, market, policy, &sized, mix.worth);
    plan.per_day = mix.profit;
    plan.bound_per_day = mix.bound;
    plan.considered = market.quotes.len() + account.blueprints.len();
    plan.worthwhile = found.len();
    plan.holding_back = bottleneck(&choices, limits, mix.profit);
    plan
}

/// Turn a chosen mix into today's steps. Public so that other ways of
/// choosing can be compared on equal terms.
pub fn steps_for(
    account: &Account,
    market: &Market,
    policy: &Policy,
    sized: &[(Candidate, f64)],
    worth: Resources,
) -> Plan {
    steps::today(account, market, policy, sized, worth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::industry_dag::make_vs_buy::BookLevel;

    fn quote(bid: f64, ask: f64, units: f64) -> Quote {
        let side = |price| Side {
            levels: vec![BookLevel {
                price,
                volume: 100_000,
            }],
            near: 1,
        };
        let day = Day {
            average: (bid + ask) / 2.0,
            highest: ask * 1.05,
            lowest: bid * 0.95,
            volume: units,
        };
        Quote::digest(side(ask), side(bid), &[day; 14], 14)
    }

    fn account() -> Account {
        Account {
            cash: 500e6,
            minutes: 60.0,
            hold_m3: 5_000.0,
            pilots: vec![Pilot {
                id: 1,
                skills: BTreeMap::new(),
                fees: SaleFees {
                    accounting_level: 5,
                    broker_percent: 1.5,
                    ..SaleFees::default()
                },
                order_slots: 3,
                job_slots: 1,
                time_factor: 1.0,
            }],
            ..Account::default()
        }
    }

    fn today(account: &Account, quotes: &HashMap<i64, Quote>) -> Plan {
        let industry = IndustryRef::default();
        let market = Market {
            quotes,
            away: None,
            industry: &industry,
            job_fees: JobFeeRates::npc_station(0.04),
            volume: &|_| Some(1.0),
        };
        plan(
            account,
            &market,
            &Policy {
                learned: false,
                ..Policy::default()
            },
        )
    }

    #[test]
    fn slots_and_job_times_follow_the_skills() {
        assert_eq!(order_slots(0, 0, 0, 0), 5);
        assert_eq!(order_slots(5, 5, 5, 5), 305);
        assert!((job_time_factor(5, 5) - 0.68).abs() < 1e-12);
    }

    #[test]
    fn bids_go_to_the_best_items_within_slots_and_cash() {
        let quotes: HashMap<i64, Quote> = (1..=6)
            .map(|i| (i, quote(1e5, 1e5 * (1.1 + 0.1 * i as f64), 200.0)))
            .collect();
        let plan = today(&account(), &quotes);
        let bids: Vec<i64> = plan
            .lines
            .iter()
            .filter(|l| matches!(l.step, Step::Bid { .. }))
            .map(|l| l.type_id)
            .collect();
        assert!(!bids.is_empty() && bids.len() <= 3);
        assert!(bids.contains(&6), "the widest margin comes first: {bids:?}");
        assert!(plan.cash <= 500e6 && plan.minutes <= 60.0 && plan.profit > 0.0);
        assert_eq!(plan.holding_back, Limit::OrderSlots);
    }

    #[test]
    fn stock_is_listed_and_beaten_orders_are_handled_first() {
        let quotes = HashMap::from([
            (1, quote(1e5, 1.4e5, 200.0)),
            (2, quote(1e5, 1.01e5, 200.0)),
        ]);
        let mut account = account();
        account.holdings.push(Holding {
            type_id: 1,
            units: 10,
            unit_cost: 1e5,
        });
        let order = |id, type_id, buy, price| OpenOrder {
            id,
            owner: 1,
            type_id,
            buy,
            price,
            units: 10,
            idle_days: 3.0,
        };
        // A buy order on an item that no longer pays, still in the book.
        account.orders = vec![order(9, 2, true, 1e5)];
        let plan = today(&account, &quotes);
        assert!(matches!(plan.lines[0].step, Step::Cancel { order: 9 }));
        assert!(plan
            .lines
            .iter()
            .any(|l| l.type_id == 1 && matches!(l.step, Step::List { units: 10, .. })));
        // A sell order above the best price is brought back to the front.
        account.holdings.clear();
        account.orders = vec![order(8, 1, false, 1.6e5)];
        let plan = today(&account, &quotes);
        assert!(plan.lines.iter().any(
            |l| matches!(l.step, Step::Reprice { order: 8, price } if price < 1.4e5 && price > 1.39e5)
        ));
    }

    #[test]
    fn an_empty_market_gives_an_empty_plan() {
        let plan = today(&account(), &HashMap::new());
        assert!(plan.lines.is_empty() && plan.profit == 0.0);
    }

    #[test]
    fn the_shipped_tables_are_read_and_doubt_paper_margins() {
        // A margin on a busy, evenly priced item earned far less than paper.
        let quote = quote(1e6, 1.1e6, 5_000.0);
        let earned = expected_return(&quote, 0.06, Way::Trade, &Policy::default()).unwrap();
        assert!(earned < 0.06, "{earned}");
        assert!(Signs::read(&quote, 0.06).is_some());
        for way in [Way::Trade, Way::Build, Way::Haul] {
            assert!(Trust::bundled().earns(way, &Signs::read(&quote, 0.3).unwrap()) != 0.0);
        }
    }
}
